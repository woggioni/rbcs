package net.woggioni.rbcs.server.memcache.client

import io.netty.buffer.Unpooled
import io.netty.channel.ChannelFactory
import io.netty.channel.nio.NioEventLoopGroup
import io.netty.channel.pool.FixedChannelPool
import io.netty.channel.socket.SocketChannel
import io.netty.channel.socket.nio.NioSocketChannel
import io.netty.handler.codec.memcache.MemcacheContent
import io.netty.handler.codec.memcache.binary.BinaryMemcacheResponse
import org.junit.jupiter.api.Assertions
import org.junit.jupiter.api.Test

import java.net.ServerSocket
import java.nio.channels.ClosedChannelException
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.TimeUnit

import net.woggioni.rbcs.common.HostAndPort
import net.woggioni.rbcs.server.memcache.MemcacheCacheConfiguration

class MemcacheClientTest {

    @Test
    fun negativeChecksumSelectsServerWithFloorMod() {
        ServerSocket(0).use { serverSocket ->
            val group = NioEventLoopGroup(1)
            val connectionPools = ConcurrentHashMap<HostAndPort, FixedChannelPool>()
            val reachableEndpoint = HostAndPort("127.0.0.1", serverSocket.localPort)
            val client = MemcacheClient(
                listOf(
                    MemcacheCacheConfiguration.Server(HostAndPort("127.0.0.1", 1), 1000, 1),
                    MemcacheCacheConfiguration.Server(reachableEndpoint, 1000, 1),
                ),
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
            var controller: MemcacheRequestController? = null

            try {
                val key = Unpooled.wrappedBuffer(byteArrayOf(0xFF.toByte()))
                val acquiredController = client.sendRequest(key, responseHandler).get(5, TimeUnit.SECONDS)
                controller = acquiredController

                Assertions.assertTrue(acquiredController.channel.isOpen)
                Assertions.assertEquals(0, key.refCnt())
            } finally {
                controller?.exceptionCaught(ClosedChannelException())
                connectionPools.values.forEach { it.closeAsync().sync() }
                client.close()
            }
        }
    }
}
