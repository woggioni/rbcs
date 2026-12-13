package net.woggioni.rbcs.server.s3

import java.net.URI
import java.time.Duration
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import io.netty.channel.ChannelFactory
import io.netty.channel.EventLoopGroup
import io.netty.channel.pool.FixedChannelPool
import io.netty.channel.socket.DatagramChannel
import io.netty.channel.socket.SocketChannel
import net.woggioni.rbcs.api.CacheHandler
import net.woggioni.rbcs.api.CacheHandlerFactory
import net.woggioni.rbcs.api.Configuration
import net.woggioni.rbcs.common.HostAndPort
import net.woggioni.rbcs.server.s3.client.S3Client

data class S3CacheConfiguration(
    val endpoint: URI?,
    val bucket: String,
    val region: String,
    val accessKey: String,
    val secretKey: String,
    val maxAge: Duration = Duration.ofDays(1),
    val keyPrefix: String? = null,
    val digestAlgorithm: String? = null,
    val compressionEnabled: Boolean = true,
    val compressionLevel: Int = -1,
    val maxConnections: Int = DEFAULT_MAX_CONNECTIONS,
    val connectionTimeoutMillis: Int = DEFAULT_CONNECTION_TIMEOUT_MILLIS,
) : Configuration.Cache {

    override fun materialize() = object : CacheHandlerFactory {

        private val connectionPools = ConcurrentHashMap<HostAndPort, FixedChannelPool>()

        override fun newHandler(
            cfg: Configuration,
            eventLoop: EventLoopGroup,
            socketChannelFactory: ChannelFactory<SocketChannel>,
            datagramChannelFactory: ChannelFactory<DatagramChannel>,
        ): CacheHandler {
            val client = S3Client(
                endpoint,
                bucket,
                region,
                accessKey,
                secretKey,
                maxConnections,
                connectionTimeoutMillis,
                eventLoop,
                socketChannelFactory,
                connectionPools
            )
            return S3CacheHandler(
                client,
                keyPrefix,
                digestAlgorithm,
                compressionEnabled,
                compressionLevel,
                cfg.connection.chunkSize,
                maxAge
            )
        }

        override fun asyncClose(): CompletableFuture<Void> {
            val result = CompletableFuture<Void>()
            val pools = connectionPools.values.toList()
            val failure = AtomicReference<Throwable>()
            val finished = AtomicInteger(0)
            if (pools.isEmpty()) {
                result.complete(null)
            } else {
                pools.forEach { pool ->
                    pool.closeAsync().addListener {
                        if (!it.isSuccess) {
                            failure.compareAndSet(null, it.cause())
                        }
                        if (finished.incrementAndGet() == pools.size) {
                            failure.get()?.let(result::completeExceptionally) ?: result.complete(null)
                        }
                    }
                }
            }
            return result
        }
    }

    override fun getNamespaceURI() = "urn:net.woggioni.rbcs.server.s3"

    override fun getTypeName() = "s3CacheType"

    companion object {
        const val DEFAULT_MAX_CONNECTIONS = 16
        const val DEFAULT_CONNECTION_TIMEOUT_MILLIS = 10_000
    }
}
