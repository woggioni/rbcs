package net.woggioni.rbcs.server.s3

import io.netty.buffer.ByteBufUtil
import io.netty.buffer.Unpooled
import io.netty.channel.Channel
import io.netty.channel.ChannelFactory
import io.netty.channel.ChannelHandler
import io.netty.channel.ChannelHandlerContext
import io.netty.channel.ChannelInboundHandlerAdapter
import io.netty.channel.ChannelOutboundHandlerAdapter
import io.netty.channel.ChannelPromise
import io.netty.channel.EventLoopGroup
import io.netty.channel.MultiThreadIoEventLoopGroup
import io.netty.channel.embedded.EmbeddedChannel
import io.netty.channel.nio.NioIoHandler
import io.netty.channel.pool.FixedChannelPool
import io.netty.channel.socket.SocketChannel
import io.netty.channel.socket.nio.NioSocketChannel
import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.Closeable
import java.io.IOException
import java.io.ObjectInputStream
import java.lang.reflect.Proxy
import java.nio.ByteBuffer
import java.nio.file.Files
import java.nio.file.Path
import java.security.MessageDigest
import java.time.Duration
import java.time.Instant
import java.util.HexFormat
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.zip.Deflater
import java.util.zip.InflaterInputStream
import kotlin.random.Random
import org.junit.jupiter.api.AfterAll
import org.junit.jupiter.api.Assertions
import org.junit.jupiter.api.BeforeAll
import org.junit.jupiter.api.BeforeEach
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.TestInstance
import org.junit.jupiter.params.ParameterizedTest
import org.junit.jupiter.params.provider.ValueSource
import net.woggioni.rbcs.api.CacheValueMetadata
import net.woggioni.rbcs.api.exception.CacheException
import net.woggioni.rbcs.api.message.CacheMessage.CacheContent
import net.woggioni.rbcs.api.message.CacheMessage.CacheGetRequest
import net.woggioni.rbcs.api.message.CacheMessage.CachePutRequest
import net.woggioni.rbcs.api.message.CacheMessage.CachePutResponse
import net.woggioni.rbcs.api.message.CacheMessage.CacheValueFoundResponse
import net.woggioni.rbcs.api.message.CacheMessage.CacheValueNotFoundResponse
import net.woggioni.rbcs.api.message.CacheMessage.LastCacheContent
import net.woggioni.rbcs.common.HostAndPort
import net.woggioni.rbcs.server.s3.client.S3Client

@TestInstance(TestInstance.Lifecycle.PER_CLASS)
class S3CacheHandlerTest {
    companion object {
        private const val ACCESS_KEY = "AKIAIOSFODNN7EXAMPLE"
        private const val SECRET_KEY = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"
        private const val REGION = "us-east-1"
        private const val BUCKET = "test-bucket"
        private const val MAX_CONNECTIONS = 8
        private const val CHUNK_SIZE = 1024
        private const val TIMEOUT_SECONDS = 10L
    }

    /** Collects the cache messages the handler writes, they would become the HTTP response in a real pipeline */
    private class ResponseCapture : ChannelOutboundHandlerAdapter() {
        val messages = LinkedBlockingQueue<Any>()

        override fun write(ctx: ChannelHandlerContext, msg: Any, promise: ChannelPromise?) {
            messages.add(msg)
        }
    }

    private class FailureCapture : ChannelInboundHandlerAdapter() {
        val failure = CompletableFuture<Throwable>()

        override fun exceptionCaught(ctx: ChannelHandlerContext, cause: Throwable) {
            failure.complete(cause)
        }
    }

    private class Exchange(handler: ChannelHandler) : Closeable {
        val channel: EmbeddedChannel
        val responses = ResponseCapture()
        val failures = FailureCapture()

        init {
            channel = EmbeddedChannel(responses, handler, failures)
        }

        /** Waits for the last message of the response, or for the failure that replaced it */
        fun response(): List<Any> {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(TIMEOUT_SECONDS)
            val messages = mutableListOf<Any>()
            while (true) {
                failures.failure.getNow(null)?.let { throw AssertionError("The request failed", it) }
                val msg = responses.messages.poll(10, TimeUnit.MILLISECONDS)
                if (msg == null) {
                    if (System.nanoTime() > deadline) throw AssertionError("Timeout waiting for the response, got $messages")
                    continue
                }
                messages.add(msg)
                if (msg is CachePutResponse || msg is CacheValueNotFoundResponse || msg is LastCacheContent) return messages
            }
        }

        fun failure() = failures.failure.get(TIMEOUT_SECONDS, TimeUnit.SECONDS)

        override fun close() {
            channel.finishAndReleaseAll()
        }
    }

    /** A cache configuration, every request gets a handler of its own like in the real server */
    private inner class Backend(
        val keyPrefix: String? = null,
        val digestAlgorithm: String? = null,
        val compressionEnabled: Boolean = true,
        val pools: ConcurrentHashMap<HostAndPort, FixedChannelPool> = this@S3CacheHandlerTest.pools,
    ) {
        /** Handlers share the pools, exactly like they do when they are created by the cache configuration */
        fun newHandler(secretKey: String = SECRET_KEY) = S3CacheHandler(
            S3Client(
                stub.endpoint,
                BUCKET,
                REGION,
                ACCESS_KEY,
                secretKey,
                MAX_CONNECTIONS,
                5000,
                group,
                ChannelFactory<SocketChannel> { NioSocketChannel() },
                pools,
            ),
            keyPrefix,
            digestAlgorithm,
            compressionEnabled,
            Deflater.DEFAULT_COMPRESSION,
            CHUNK_SIZE,
            Duration.ofDays(1),
        )

        fun put(key: String, content: ByteArray, metadata: CacheValueMetadata = CacheValueMetadata(null, null)) =
            Exchange(newHandler()).use { exchange ->
                exchange.channel.writeInbound(CachePutRequest(key, metadata))
                var offset = 0
                while (offset < content.size) {
                    val end = minOf(offset + CHUNK_SIZE, content.size)
                    val piece = Unpooled.wrappedBuffer(content, offset, end - offset)
                    exchange.channel.writeInbound(if (end < content.size) CacheContent(piece) else LastCacheContent(piece))
                    offset = end
                }
                if (content.isEmpty()) exchange.channel.writeInbound(LastCacheContent(Unpooled.EMPTY_BUFFER))
                exchange.response()
            }

        fun get(key: String) = Exchange(newHandler()).use { exchange ->
            exchange.channel.writeInbound(CacheGetRequest(key))
            exchange.response()
        }
    }

    private lateinit var stub: StubS3
    private lateinit var group: EventLoopGroup
    private val pools = ConcurrentHashMap<HostAndPort, FixedChannelPool>()

    @BeforeAll
    fun startS3() {
        stub = StubS3(ACCESS_KEY, SECRET_KEY, REGION, BUCKET)
        group = MultiThreadIoEventLoopGroup(1, NioIoHandler.newFactory())
    }

    @BeforeEach
    fun resetS3() {
        stub.requests.clear()
        stub.objects.clear()
    }

    @AfterAll
    fun stopS3() {
        pools.values.forEach { it.closeAsync().sync() }
        group.shutdownGracefully().sync()
        stub.close()
    }

    @Test
    fun putStoresASignedObjectWithTheRedisLayout() {
        val content = randomBytes(10_000)
        val metadata = CacheValueMetadata("attachment; filename=\"result.zip\"", "application/zip")

        val response = Backend().put("key1", content, metadata)

        Assertions.assertEquals("key1", (response.single() as CachePutResponse).key)
        val stored = stub.objects["key1"] ?: Assertions.fail("The object wasn't stored")
        stored.content.inputStream().use { body ->
            val metadataSize = ByteBuffer.wrap(body.readNBytes(Int.SIZE_BYTES)).int
            assertMetadata(metadata, ObjectInputStream(ByteArrayInputStream(body.readNBytes(metadataSize))).readObject())
            InflaterInputStream(body).use { Assertions.assertArrayEquals(content, it.readBytes()) }
        }
        val now = Instant.now()
        val expires = Instant.parse(stored.expires ?: Assertions.fail("The object has no expiration"))
        Assertions.assertTrue(now.isBefore(expires) && expires.isBefore(now.plus(Duration.ofDays(2))))
        // The stub only answers successful requests whose signature and payload hash it could verify
        Assertions.assertEquals(listOf("PUT /test-bucket/key1"), stub.requests.toList())
        // A single pool serves every handler of the configuration
        Assertions.assertEquals(1, pools.size)
    }

    @ParameterizedTest
    @ValueSource(booleans = [true, false])
    fun getStreamsBackWhatWasPut(compressionEnabled: Boolean) {
        val backend = Backend(compressionEnabled = compressionEnabled)
        val content = randomBytes(10_000)
        val metadata = CacheValueMetadata("attachment; filename=\"result.zip\"", "application/zip")
        backend.put("some key/with space", content, metadata)

        val response = backend.get("some key/with space")

        val head = response.first() as CacheValueFoundResponse
        assertMetadata(metadata, head.metadata)
        Assertions.assertArrayEquals(content, payload(response))
        Assertions.assertEquals("GET /test-bucket/some%20key/with%20space", stub.requests.last())
    }

    @Test
    fun emptyEntryRoundTrips() {
        val backend = Backend()
        backend.put("key", ByteArray(0))

        val response = backend.get("key")

        Assertions.assertTrue(response.first() is CacheValueFoundResponse)
        Assertions.assertArrayEquals(ByteArray(0), payload(response))
    }

    @Test
    fun keysArePrefixedAndDigested() {
        val digest = HexFormat.of().formatHex(MessageDigest.getInstance("SHA-256").digest("key".toByteArray()))

        Backend(keyPrefix = "rbcs", digestAlgorithm = "SHA-256").put("key", byteArrayOf(1))

        Assertions.assertNotNull(stub.objects["rbcs/$digest"])
        Assertions.assertEquals("PUT /test-bucket/rbcs/$digest", stub.requests.last())
    }

    @Test
    fun concurrentRequestsShareThePool() {
        val backend = Backend()
        val threads = (1..(MAX_CONNECTIONS * 2)).map { index ->
            Thread.ofVirtual().name("test-$index").unstarted {
                val content = randomBytes(40_000)
                backend.put("concurrent-$index", content)
                Assertions.assertArrayEquals(content, payload(backend.get("concurrent-$index")))
            }
        }
        threads.forEach(Thread::start)
        threads.forEach { it.join(TimeUnit.SECONDS.toMillis(TIMEOUT_SECONDS)) }

        Assertions.assertTrue(threads.none(Thread::isAlive))
        Assertions.assertEquals(1, pools.size)
    }

    @Test
    fun getReportsAMissingObject() {
        val response = Backend().get("missing")

        Assertions.assertEquals("missing", (response.single() as CacheValueNotFoundResponse).key)
    }

    @Test
    fun expiredObjectIsReportedMissingAndDeleted() {
        val backend = Backend()
        backend.put("key", byteArrayOf(1))
        stub.objects["key"]!!.expires = Instant.now().minusSeconds(60).toString()

        val response = backend.get("key")

        Assertions.assertEquals("key", (response.single() as CacheValueNotFoundResponse).key)
        await("the expired entry wasn't deleted") { "DELETE /test-bucket/key" in stub.requests }
        Assertions.assertNull(stub.objects["key"])
    }

    @Test
    fun corruptObjectIsReportedMissing() {
        val backend = Backend()
        backend.put("key", byteArrayOf(1))
        stub.objects["key"] = StubS3.StoredObject(ByteArray(0), null)

        val response = backend.get("key")

        Assertions.assertEquals("key", (response.single() as CacheValueNotFoundResponse).key)
    }

    @Test
    fun s3FailureBecomesACacheException() {
        stub.failingStatus = 500
        val failure = try {
            Exchange(Backend().newHandler()).use { exchange ->
                exchange.channel.writeInbound(CacheGetRequest("key"))
                exchange.failure()
            }
        } finally {
            stub.failingStatus = null
        }

        val cause = failure as CacheException
        Assertions.assertTrue(cause.message!!.contains("status 500") && cause.message!!.contains("InternalError"))
    }

    @Test
    fun wrongCredentialsAreRejected() {
        val failure = Exchange(Backend().newHandler(secretKey = "not-the-secret-key")).use { exchange ->
            exchange.channel.writeInbound(CacheGetRequest("key"))
            exchange.failure()
        }

        val cause = failure as CacheException
        Assertions.assertTrue(cause.message!!.contains("SignatureDoesNotMatch"))
    }

    @Test
    fun connectionDroppedByS3FailsTheRequestAndThePoolRecovers() {
        val backend = Backend()
        stub.truncateNextResponse = true
        val failure = Exchange(backend.newHandler()).use { exchange ->
            exchange.channel.writeInbound(CachePutRequest("key", CacheValueMetadata(null, null)))
            exchange.channel.writeInbound(LastCacheContent(Unpooled.wrappedBuffer(byteArrayOf(1))))
            exchange.failure()
        }

        Assertions.assertTrue(failure is IOException)
        val content = randomBytes(10_000)
        backend.put("key", content)
        Assertions.assertArrayEquals(content, payload(backend.get("key")))
    }

    @Test
    fun disconnectDuringUploadDiscardsTheTemporaryFile() {
        val temporaryFiles = countTemporaryFiles()
        stub.gate = CountDownLatch(1)
        Exchange(Backend().newHandler()).use { exchange ->
            try {
                exchange.channel.writeInbound(CachePutRequest("key", CacheValueMetadata(null, null)))
                exchange.channel.writeInbound(LastCacheContent(Unpooled.wrappedBuffer(randomBytes(10_000))))
                await("the stub didn't receive the upload") { stub.requests.any { it.startsWith("PUT /") } }
                Assertions.assertEquals(temporaryFiles + 1, countTemporaryFiles())

                exchange.channel.close().sync()

                await("the temporary file wasn't deleted") { countTemporaryFiles() == temporaryFiles }
                Assertions.assertNull(exchange.responses.messages.poll())
            } finally {
                stub.gate!!.countDown()
                stub.gate = null
            }
        }
    }

    @Test
    fun responseReadingPausesWhileTheClientIsNotWritable() {
        val backend = Backend()
        val content = randomBytes(10_000)
        backend.put("key", content)
        stub.gate = CountDownLatch(1)
        val handler = backend.newHandler()
        Exchange(handler).use { exchange ->
            try {
                val ctx = exchange.channel.pipeline().context(handler)
                exchange.channel.writeInbound(CacheGetRequest("key"))
                await("the stub didn't receive the request") { "GET /test-bucket/key" in stub.requests }
                handler.channelWritabilityChanged(notWritable(ctx))
                stub.gate!!.countDown()

                // The stub answered by now, but nothing of it reached the client
                Assertions.assertNull(exchange.responses.messages.poll(500, TimeUnit.MILLISECONDS))

                handler.channelWritabilityChanged(ctx)
                val response = exchange.response()
                Assertions.assertTrue(response.first() is CacheValueFoundResponse)
                Assertions.assertArrayEquals(content, payload(response))
            } finally {
                stub.gate!!.countDown()
                stub.gate = null
            }
        }
    }

    private fun assertMetadata(expected: CacheValueMetadata, actual: Any?) {
        val actualMetadata = actual as CacheValueMetadata
        Assertions.assertEquals(expected.contentDisposition, actualMetadata.contentDisposition)
        Assertions.assertEquals(expected.mimeType, actualMetadata.mimeType)
    }

    /** The same context, with a channel claiming that it isn't writable any more */
    @Suppress("UNCHECKED_CAST")
    private fun notWritable(ctx: ChannelHandlerContext): ChannelHandlerContext {
        val channel = Proxy.newProxyInstance(Channel::class.java.classLoader, arrayOf(Channel::class.java)) { _, method, args ->
            if (method.name == "isWritable") false else method.invoke(ctx.channel(), *args.orEmpty())
        } as Channel
        return Proxy.newProxyInstance(ChannelHandlerContext::class.java.classLoader, arrayOf(ChannelHandlerContext::class.java)) { _, method, args ->
            if (method.name == "channel") channel else method.invoke(ctx, *args.orEmpty())
        } as ChannelHandlerContext
    }

    private fun payload(messages: List<Any>): ByteArray {
        val result = ByteArrayOutputStream()
        messages.filterIsInstance<CacheContent>().forEach { chunk ->
            result.write(ByteBufUtil.getBytes(chunk.content()))
            chunk.release()
        }
        return result.toByteArray()
    }

    private fun await(message: String, condition: () -> Boolean) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(TIMEOUT_SECONDS)
        while (!condition()) {
            if (System.nanoTime() > deadline) throw AssertionError("Timeout waiting for $message")
            Thread.sleep(10)
        }
    }

    private fun countTemporaryFiles() = Files.list(Path.of(System.getProperty("java.io.tmpdir"))).use { paths ->
        paths.filter { it.fileName.toString().startsWith("rbcs-server-s3") }.count()
    }

    private fun randomBytes(size: Int) = Random(size).nextBytes(size)
}
