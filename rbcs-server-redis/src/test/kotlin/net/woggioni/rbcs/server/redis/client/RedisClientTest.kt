package net.woggioni.rbcs.server.redis.client

import io.netty.buffer.ByteBufAllocator
import io.netty.channel.Channel
import io.netty.channel.ChannelFactory
import io.netty.channel.nio.NioEventLoopGroup
import io.netty.channel.pool.FixedChannelPool
import io.netty.channel.socket.SocketChannel
import io.netty.channel.socket.nio.NioSocketChannel
import io.netty.handler.codec.redis.RedisMessage
import org.junit.jupiter.api.Assertions
import org.junit.jupiter.api.Test

import java.net.ServerSocket
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.TimeUnit

import net.woggioni.rbcs.common.HostAndPort
import net.woggioni.rbcs.server.redis.RedisCacheConfiguration

class RedisClientTest {

    @Test
    fun closedConnectionReleasesPoolSlot() {
        ServerSocket(0).use { serverSocket ->
            val group = NioEventLoopGroup(1)
            val connectionPools = ConcurrentHashMap<HostAndPort, FixedChannelPool>()
            val endpoint = HostAndPort("127.0.0.1", serverSocket.localPort)
            val client = RedisClient(
                listOf(RedisCacheConfiguration.Server(endpoint, 1000, 1)),
                1024,
                group,
                ChannelFactory<SocketChannel> { NioSocketChannel() },
                connectionPools,
            )
            val responseHandler = object : RedisResponseHandler {
                override fun responseReceived(response: RedisMessage) {}

                override fun exceptionCaught(ex: Throwable) {}
            }
            val channels = mutableListOf<Channel>()

            try {
                val firstChannel = client.sendCommand(
                    byteArrayOf(1),
                    ByteBufAllocator.DEFAULT,
                    responseHandler,
                ).get(5, TimeUnit.SECONDS)
                channels.add(firstChannel)
                firstChannel.close().sync()

                val replacementChannel = client.sendCommand(
                    byteArrayOf(2),
                    ByteBufAllocator.DEFAULT,
                    responseHandler,
                ).get(5, TimeUnit.SECONDS)
                channels.add(replacementChannel)

                Assertions.assertTrue(replacementChannel.isOpen)
            } finally {
                channels.forEach {
                    if (it.isOpen) it.close().sync()
                }
                connectionPools.values.forEach { it.closeAsync().sync() }
                client.close()
            }
        }
    }
}
