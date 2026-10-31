package net.woggioni.rbcs.server.memcache

import io.netty.buffer.Unpooled
import io.netty.channel.ChannelFactory
import io.netty.channel.embedded.EmbeddedChannel
import io.netty.channel.nio.NioEventLoopGroup
import io.netty.channel.pool.FixedChannelPool
import io.netty.channel.socket.nio.NioSocketChannel
import io.netty.channel.socket.SocketChannel
import io.netty.handler.codec.memcache.MemcacheContent
import io.netty.handler.codec.memcache.binary.BinaryMemcacheResponse
import org.junit.jupiter.api.Assertions
import org.junit.jupiter.api.Test

import java.net.ServerSocket
import java.nio.channels.ClosedChannelException
import java.time.Duration
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.TimeUnit
import java.util.zip.Deflater

import net.woggioni.rbcs.api.CacheValueMetadata
import net.woggioni.rbcs.api.message.CacheMessage.CacheContent
import net.woggioni.rbcs.api.message.CacheMessage.CachePutRequest
import net.woggioni.rbcs.common.HostAndPort
import net.woggioni.rbcs.server.memcache.client.MemcacheClient
import net.woggioni.rbcs.server.memcache.client.MemcacheRequestController
import net.woggioni.rbcs.server.memcache.client.MemcacheResponseHandler

class MemcacheCacheHandlerDisconnectTest {

    @Test
    fun maxConnectionsOneRecoversWhenPoolAcquisitionFinishesAfterDisconnect() {
        ServerSocket(0).use { serverSocket ->
            val group = NioEventLoopGroup(1)
            val connectionPools = ConcurrentHashMap<HostAndPort, FixedChannelPool>()
            val endpoint = HostAndPort("127.0.0.1", serverSocket.localPort)
            val client = MemcacheClient(
                listOf(MemcacheCacheConfiguration.Server(endpoint, 1000, 1)),
                1024,
                group,
                ChannelFactory<SocketChannel> { NioSocketChannel() },
                connectionPools,
            )
            val responseHandler = object : MemcacheResponseHandler {
                override fun responseReceived(response: BinaryMemcacheResponse) {}

                override fun contentReceived(content: MemcacheContent) {}

                override fun exceptionCaught(ex: Throwable) {}
            }
            val channel = EmbeddedChannel(
                MemcacheCacheHandler(
                    client,
                    null,
                    null,
                    false,
                    Deflater.DEFAULT_COMPRESSION,
                    1024,
                    Duration.ofDays(1),
                )
            )
            var controller: MemcacheRequestController? = null

            try {
                val blockingController = client.sendRequest(
                    Unpooled.wrappedBuffer("blocking".toByteArray()),
                    responseHandler,
                ).get(5, TimeUnit.SECONDS)
                controller = blockingController
                channel.writeInbound(CachePutRequest("key", CacheValueMetadata(null, null)))
                channel.writeInbound(CacheContent(Unpooled.wrappedBuffer(byteArrayOf(1))))
                channel.close().sync()

                blockingController.exceptionCaught(ClosedChannelException())
                controller = null

                val recoveredController = client.sendRequest(
                    Unpooled.wrappedBuffer("recovered".toByteArray()),
                    responseHandler,
                ).get(5, TimeUnit.SECONDS)
                controller = recoveredController
                Assertions.assertTrue(recoveredController.channel.isOpen)
            } finally {
                controller?.exceptionCaught(ClosedChannelException())
                channel.finishAndReleaseAll()
                connectionPools.values.forEach { it.closeAsync().sync() }
                client.close()
            }
        }
    }
}
