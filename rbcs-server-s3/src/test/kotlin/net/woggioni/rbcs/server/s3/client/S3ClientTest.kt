package net.woggioni.rbcs.server.s3.client

import io.netty.channel.Channel
import io.netty.channel.ChannelFactory
import io.netty.channel.EventLoopGroup
import io.netty.channel.MultiThreadIoEventLoopGroup
import io.netty.channel.nio.NioIoHandler
import io.netty.channel.pool.FixedChannelPool
import io.netty.channel.socket.SocketChannel
import io.netty.channel.socket.nio.NioSocketChannel
import io.netty.handler.codec.http.HttpMethod
import io.netty.handler.codec.http.HttpObject
import io.netty.handler.codec.http.LastHttpContent
import io.netty.util.ReferenceCountUtil
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.TimeUnit
import org.junit.jupiter.api.AfterAll
import org.junit.jupiter.api.Assertions
import org.junit.jupiter.api.BeforeAll
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.TestInstance
import net.woggioni.rbcs.common.HostAndPort
import net.woggioni.rbcs.server.s3.SigV4Signer
import net.woggioni.rbcs.server.s3.StubS3

@TestInstance(TestInstance.Lifecycle.PER_CLASS)
class S3ClientTest {
    companion object {
        private const val ACCESS_KEY = "AKIAIOSFODNN7EXAMPLE"
        private const val SECRET_KEY = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"
        private const val REGION = "us-east-1"
        private const val BUCKET = "test-bucket"
    }

    /** Drops whatever comes back from the stub, waiting for the end of the response is what matters */
    private open class DiscardingResponseHandler : S3ResponseHandler {
        override fun responseReceived(response: HttpObject) {
            ReferenceCountUtil.release(response)
        }

        override fun exceptionCaught(ex: Throwable) {
            throw AssertionError(ex)
        }
    }

    private lateinit var stub: StubS3
    private lateinit var group: EventLoopGroup

    @BeforeAll
    fun startS3() {
        stub = StubS3(ACCESS_KEY, SECRET_KEY, REGION, BUCKET)
        group = MultiThreadIoEventLoopGroup(1, NioIoHandler.newFactory())
    }

    @AfterAll
    fun stopS3() {
        group.shutdownGracefully().sync()
        stub.close()
    }

    @Test
    fun connectionGoesBackToThePoolReading() {
        // A single connection forces the second exchange to reuse the first one
        val pools = ConcurrentHashMap<HostAndPort, FixedChannelPool>()
        val client = S3Client(
            stub.endpoint,
            BUCKET,
            REGION,
            ACCESS_KEY,
            SECRET_KEY,
            1,
            5000,
            group,
            ChannelFactory<SocketChannel> { NioSocketChannel() },
            pools,
        )
        var paused: Channel? = null
        val pausingResponseHandler = object : DiscardingResponseHandler() {
            override fun responseReceived(response: HttpObject) {
                // What the cache handler does on the connection while its client isn't writable
                if (response is LastHttpContent) paused?.config()?.isAutoRead = false
                super.responseReceived(response)
            }
        }
        try {
            val first = client.send(pausingResponseHandler).get(10, TimeUnit.SECONDS)
            paused = first
            first.send(client.buildRequest(HttpMethod.GET, "key", SigV4Signer.EMPTY_SHA256)) {
                throw AssertionError(it)
            }

            val second = client.send(DiscardingResponseHandler()).get(10, TimeUnit.SECONDS)

            Assertions.assertSame(first, second)
            Assertions.assertTrue(second.config().isAutoRead, "The reading of the pooled connection is still paused")
        } finally {
            pools.values.forEach { it.closeAsync().sync() }
        }
    }
}
