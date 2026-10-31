package net.woggioni.rbcs.server.test

import io.netty.buffer.Unpooled
import io.netty.channel.embedded.EmbeddedChannel
import org.junit.jupiter.api.Assertions
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir

import java.nio.ByteBuffer
import java.nio.file.Files
import java.nio.file.Path
import java.time.Duration
import java.util.Base64
import java.util.zip.Deflater

import net.woggioni.rbcs.api.CacheValueMetadata
import net.woggioni.rbcs.api.message.CacheMessage.CacheContent
import net.woggioni.rbcs.api.message.CacheMessage.CachePutRequest
import net.woggioni.rbcs.server.cache.FileSystemCache
import net.woggioni.rbcs.server.cache.FileSystemCacheHandler
import net.woggioni.rbcs.server.cache.InMemoryCache
import net.woggioni.rbcs.server.cache.InMemoryCacheHandler

class CacheHandlerDisconnectTest {

    @Test
    fun fileSystemPutCleansTemporaryFileAndPreservesCommittedEntry(@TempDir testDir: Path) {
        val cache = FileSystemCache(testDir, Duration.ofDays(1))
        val metadata = CacheValueMetadata(null, null)
        val entryKey = Base64.getUrlEncoder().encodeToString("key".toByteArray())
        val committedSink = cache.put(entryKey, metadata)
        committedSink.channel.write(ByteBuffer.wrap(byteArrayOf(1)))
        committedSink.commit()
        val channel = EmbeddedChannel(
            FileSystemCacheHandler(cache, null, false, Deflater.DEFAULT_COMPRESSION, 1024)
        )

        try {
            channel.writeInbound(CachePutRequest("key", metadata))
            channel.writeInbound(CacheContent(Unpooled.wrappedBuffer(byteArrayOf(2))))
            Assertions.assertTrue(hasTemporaryFiles(testDir))

            channel.close().sync()

            Assertions.assertFalse(hasTemporaryFiles(testDir))
            Assertions.assertTrue(Files.exists(testDir.resolve(entryKey)))
        } finally {
            channel.finishAndReleaseAll()
            cache.asyncClose().get()
        }
    }

    @Test
    fun inMemoryPutReleasesBufferedContent() {
        val cache = InMemoryCache(Duration.ofDays(1), 1024)
        val channel = EmbeddedChannel(
            InMemoryCacheHandler(cache, null, false, Deflater.DEFAULT_COMPRESSION)
        )
        val content = Unpooled.buffer().apply {
            writeByte(1)
        }

        try {
            channel.writeInbound(CachePutRequest("key", CacheValueMetadata(null, null)))
            channel.writeInbound(CacheContent(content))
            Assertions.assertEquals(1, content.refCnt())

            channel.close().sync()

            Assertions.assertEquals(0, content.refCnt())
        } finally {
            channel.finishAndReleaseAll()
            cache.asyncClose().get()
        }
    }

    private fun hasTemporaryFiles(root: Path): Boolean = Files.list(root).use { paths ->
        paths.anyMatch { it.fileName.toString().endsWith(".tmp") }
    }
}
