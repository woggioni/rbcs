package net.woggioni.rbcs.server.s3

import java.net.URI
import java.time.Duration
import io.netty.channel.ChannelFactory
import io.netty.channel.EventLoopGroup
import io.netty.channel.socket.DatagramChannel
import io.netty.channel.socket.SocketChannel
import net.woggioni.rbcs.api.CacheHandler
import net.woggioni.rbcs.api.CacheHandlerFactory
import net.woggioni.rbcs.api.Configuration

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
) : Configuration.Cache {

    override fun materialize() = object : CacheHandlerFactory {

        private val client = S3Client(endpoint, bucket, region, accessKey, secretKey)

        override fun newHandler(
            cfg: Configuration,
            eventLoop: EventLoopGroup,
            socketChannelFactory: ChannelFactory<SocketChannel>,
            datagramChannelFactory: ChannelFactory<DatagramChannel>,
        ): CacheHandler {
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

        override fun asyncClose() = client.asyncClose()
    }

    override fun getNamespaceURI() = "urn:net.woggioni.rbcs.server.s3"

    override fun getTypeName() = "s3CacheType"
}
