package net.woggioni.rbcs.server.s3.client

import java.io.IOException
import java.net.InetSocketAddress
import java.net.URI
import java.nio.charset.StandardCharsets
import java.time.ZoneOffset
import java.time.ZonedDateTime
import java.time.format.DateTimeFormatter
import java.util.Locale
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean
import io.netty.util.concurrent.Future as NettyFuture
import io.netty.buffer.ByteBuf
import io.netty.bootstrap.Bootstrap
import io.netty.channel.Channel
import io.netty.channel.ChannelFactory
import io.netty.channel.ChannelHandlerContext
import io.netty.channel.ChannelOption
import io.netty.channel.EventLoopGroup
import io.netty.channel.SimpleChannelInboundHandler
import io.netty.channel.pool.AbstractChannelPoolHandler
import io.netty.channel.pool.FixedChannelPool
import io.netty.channel.socket.SocketChannel
import io.netty.handler.codec.http.DefaultHttpRequest
import io.netty.handler.codec.http.HttpHeaderNames
import io.netty.handler.codec.http.HttpHeaderValues
import io.netty.handler.codec.http.HttpClientCodec
import io.netty.handler.codec.http.HttpMethod
import io.netty.handler.codec.http.HttpObject
import io.netty.handler.codec.http.HttpRequest
import io.netty.handler.codec.http.HttpVersion
import io.netty.handler.codec.http.LastHttpContent
import io.netty.handler.ssl.SslContext
import io.netty.handler.ssl.SslContextBuilder
import io.netty.handler.stream.ChunkedInput
import io.netty.handler.stream.ChunkedWriteHandler
import io.netty.util.concurrent.GenericFutureListener
import net.woggioni.rbcs.common.HostAndPort
import net.woggioni.rbcs.server.s3.SigV4Signer

/**
 * Minimal S3 client covering the object operations needed by the cache,
 * every request is signed with AWS Signature Version 4
 */
class S3Client(
    endpoint: URI?,
    bucket: String,
    region: String,
    accessKey: String,
    secretKey: String,
    private val maxConnections: Int,
    private val connectionTimeoutMillis: Int,
    private val group: EventLoopGroup,
    private val channelFactory: ChannelFactory<SocketChannel>,
    private val connectionPools: ConcurrentHashMap<HostAndPort, FixedChannelPool>,
) {
    private val signer = SigV4Signer(accessKey, secretKey, region)

    /** Requests go to the bucket's virtual host on AWS and to `<endpoint>/<bucket>/<object>` on a custom endpoint */
    private val baseUri = endpoint?.toString()?.trimEnd('/')?.let(URI::create)
        ?: URI("https", null, "$bucket.s3.$region.amazonaws.com", -1, null, null, null)
    private val secure = baseUri.scheme.equals("https", ignoreCase = true)
    private val defaultPort = if (secure) 443 else 80
    private val address = HostAndPort(baseUri.host, baseUri.port.takeIf { it > 0 } ?: defaultPort)
    private val hostHeader = if (address.port == defaultPort) address.host else address.toString()
    private val pathPrefix = baseUri.rawPath.trimEnd('/') + (if (endpoint == null) "" else "/$bucket")

    private fun newConnectionPool(): FixedChannelPool {
        val bootstrap = Bootstrap().apply {
            group(group)
            channelFactory(channelFactory)
            option(ChannelOption.SO_KEEPALIVE, true)
            option(ChannelOption.CONNECT_TIMEOUT_MILLIS, connectionTimeoutMillis)
            remoteAddress(InetSocketAddress(address.host, address.port))
        }
        val channelPoolHandler = object : AbstractChannelPoolHandler() {
            override fun channelCreated(ch: Channel) {
                val pipeline = ch.pipeline()
                if (secure) pipeline.addLast(sslContext.newHandler(ch.alloc(), address.host, address.port))
                pipeline.addLast(HttpClientCodec())
                pipeline.addLast(ChunkedWriteHandler())
            }

            override fun channelReleased(ch: Channel) {
                // A slow client can have had the response reading paused, the next request on this
                // connection has to receive its own response
                ch.config().isAutoRead = true
            }
        }
        return FixedChannelPool(bootstrap, channelPoolHandler, maxConnections)
    }

    /**
     * Acquires a pooled connection for a new exchange and installs a handler forwarding the response to
     * [responseHandler], the request can be written once the returned future completes
     */
    fun send(responseHandler: S3ResponseHandler): CompletableFuture<Channel> {
        val result = CompletableFuture<Channel>()
        val pool = connectionPools.computeIfAbsent(address) { newConnectionPool() }
        pool.acquire().addListener(object : GenericFutureListener<NettyFuture<Channel>> {
            override fun operationComplete(channelFuture: NettyFuture<Channel>) {
                if (!channelFuture.isSuccess) {
                    result.completeExceptionally(channelFuture.cause())
                    return
                }
                val channel = channelFuture.now
                val released = AtomicBoolean()
                fun releaseChannel() {
                    if (released.compareAndSet(false, true)) pool.release(channel)
                }
                val pipeline = channel.pipeline()
                var done = false
                val handler = object : SimpleChannelInboundHandler<HttpObject>(false) {
                    override fun channelRead0(ctx: ChannelHandlerContext, msg: HttpObject) {
                        responseHandler.responseReceived(msg)
                        // The response is over, or the response handler gave up on it by closing the channel
                        if (msg is LastHttpContent || !ctx.channel().isActive) {
                            done = true
                            pipeline.remove(this)
                            releaseChannel()
                        }
                    }

                    override fun channelInactive(ctx: ChannelHandlerContext) {
                        if (!done) {
                            done = true
                            releaseChannel()
                            responseHandler.exceptionCaught(IOException("The S3 endpoint closed the connection"))
                        }
                        ctx.fireChannelInactive()
                    }

                    override fun exceptionCaught(ctx: ChannelHandlerContext, cause: Throwable) {
                        done = true
                        pipeline.remove(this)
                        ctx.close()
                        releaseChannel()
                        responseHandler.exceptionCaught(cause)
                    }
                }
                pipeline.addLast(handler)
                result.complete(channel)
            }
        })
        return result
    }

    /** Builds the signed head of a request, the caller writes the body right after it when there is one */
    fun buildRequest(
        method: HttpMethod,
        objectKey: String,
        payloadHash: String,
        metadata: Map<String, String> = emptyMap(),
    ): HttpRequest {
        val path = "$pathPrefix/${encodeKey(objectKey)}"
        val signedHeaders = sortedMapOf(
            "host" to hostHeader,
            "x-amz-date" to AMZ_DATE_FORMAT.format(ZonedDateTime.now(ZoneOffset.UTC)),
            "x-amz-content-sha256" to payloadHash,
        ).apply { putAll(metadata) }
        return DefaultHttpRequest(HttpVersion.HTTP_1_1, method, path).apply {
            signedHeaders.forEach { (name, value) -> headers().set(name, value) }
            headers().set(HttpHeaderNames.CONNECTION, HttpHeaderValues.KEEP_ALIVE)
            headers().set(HttpHeaderNames.AUTHORIZATION, signer.authorizationHeader(method.name(), path, signedHeaders))
        }
    }

    private fun encodeKey(key: String) = buildString {
        for (byte in key.toByteArray(StandardCharsets.UTF_8)) {
            val c = (byte.toInt() and 0xFF).toChar()
            append(
                when (c) {
                    in 'a'..'z', in 'A'..'Z', in '0'..'9', '-', '.', '_', '~', '/' -> c
                    else -> "%%%02X".format(Locale.ROOT, byte.toInt() and 0xFF)
                }
            )
        }
    }

    companion object {
        const val EXPIRES_METADATA = "x-amz-meta-expires"

        private val AMZ_DATE_FORMAT = DateTimeFormatter.ofPattern("yyyyMMdd'T'HHmmss'Z'", Locale.ROOT).withZone(ZoneOffset.UTC)
        private val sslContext: SslContext by lazy { SslContextBuilder.forClient().build() }
    }
}

/**
 * Writes a request without a body. The last content has to be written even then,
 * or the encoder of the pooled connection is left waiting for it
 */
internal fun Channel.send(request: HttpRequest, onFailure: (Throwable) -> Unit) {
    write(request)
    writeAndFlush(LastHttpContent.EMPTY_LAST_CONTENT).addListener {
        if (!it.isSuccess) onFailure(it.cause())
    }
}

/** Writes a request whose body is streamed, the last content closes the request once the stream is over */
internal fun Channel.send(request: HttpRequest, body: ChunkedInput<ByteBuf>, onFailure: (Throwable) -> Unit) {
    write(request)
    write(body)
    writeAndFlush(LastHttpContent.EMPTY_LAST_CONTENT).addListener {
        if (!it.isSuccess) onFailure(it.cause())
    }
}
