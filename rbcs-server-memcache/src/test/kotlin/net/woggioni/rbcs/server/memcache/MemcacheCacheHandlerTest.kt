package net.woggioni.rbcs.server.memcache

import io.netty.channel.ChannelFactory
import io.netty.channel.ChannelHandlerContext
import io.netty.channel.ChannelInboundHandlerAdapter
import io.netty.channel.embedded.EmbeddedChannel
import io.netty.channel.nio.NioEventLoopGroup
import io.netty.channel.pool.FixedChannelPool
import io.netty.channel.socket.SocketChannel
import io.netty.channel.socket.nio.NioSocketChannel
import org.junit.jupiter.api.Assertions
import org.junit.jupiter.api.Test

import java.net.ServerSocket
import java.time.Duration
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.TimeUnit
import java.util.zip.Deflater

import net.woggioni.rbcs.api.message.CacheMessage.CacheGetRequest
import net.woggioni.rbcs.common.HostAndPort
import net.woggioni.rbcs.server.memcache.client.MemcacheClient

class MemcacheCacheHandlerTest {

    @Test
    fun getFailsWhenConnectionAcquisitionFails() {
        val port = ServerSocket(0).use { it.localPort }
        val group = NioEventLoopGroup(1)
        val connectionPools = ConcurrentHashMap<HostAndPort, FixedChannelPool>()
        val client = MemcacheClient(
            listOf(
                MemcacheCacheConfiguration.Server(HostAndPort("127.0.0.1", port), 1000, 1)
            ),
            1024,
            group,
            ChannelFactory<SocketChannel> { NioSocketChannel() },
            connectionPools,
        )
        val failure = CompletableFuture<Throwable>()
        val channel = EmbeddedChannel(
            MemcacheCacheHandler(
                client,
                null,
                null,
                false,
                Deflater.DEFAULT_COMPRESSION,
                1024,
                Duration.ofDays(1),
            ),
            object : ChannelInboundHandlerAdapter() {
                override fun exceptionCaught(ctx: ChannelHandlerContext, cause: Throwable) {
                    failure.complete(cause)
                }
            },
        )

        try {
            channel.writeInbound(CacheGetRequest("key"))

            Assertions.assertNotNull(failure.get(5, TimeUnit.SECONDS))
        } finally {
            channel.finishAndReleaseAll()
            connectionPools.values.forEach { it.closeAsync().sync() }
            client.close()
        }
    }
}
