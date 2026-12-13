package net.woggioni.rbcs.server.s3

import io.netty.bootstrap.ServerBootstrap
import io.netty.buffer.ByteBuf
import io.netty.buffer.Unpooled
import io.netty.channel.Channel
import io.netty.channel.ChannelFactory
import io.netty.channel.ChannelHandlerContext
import io.netty.channel.ChannelInitializer
import io.netty.channel.EventLoopGroup
import io.netty.channel.MultiThreadIoEventLoopGroup
import io.netty.channel.SimpleChannelInboundHandler
import io.netty.channel.nio.NioIoHandler
import io.netty.channel.socket.ServerSocketChannel
import io.netty.channel.socket.nio.NioServerSocketChannel
import io.netty.handler.codec.http.DefaultFullHttpResponse
import io.netty.handler.codec.http.DefaultHttpResponse
import io.netty.handler.codec.http.FullHttpRequest
import io.netty.handler.codec.http.HttpHeaderNames
import io.netty.handler.codec.http.HttpObjectAggregator
import io.netty.handler.codec.http.HttpResponseStatus
import io.netty.handler.codec.http.HttpServerCodec
import io.netty.handler.codec.http.HttpUtil
import io.netty.handler.codec.http.HttpVersion
import java.net.InetSocketAddress
import java.net.URI
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import net.woggioni.rbcs.server.s3.client.S3Client

/**
 * In memory S3 endpoint, it verifies the signature and the payload hash of every request
 */
class StubS3(
    private val accessKey: String,
    private val secretKey: String,
    private val region: String = "us-east-1",
    private val bucket: String = "test-bucket",
) : AutoCloseable {
    class StoredObject(val content: ByteArray, var expires: String?)

    val objects = ConcurrentHashMap<String, StoredObject>()
    val requests = CopyOnWriteArrayList<String>()

    /** When set every request is rejected with this status code */
    @Volatile
    var failingStatus: Int? = null

    /** When set, requests are answered only once the latch has been opened */
    @Volatile
    var gate: CountDownLatch? = null

    /** When set, the next response is cut short and the connection is dropped, like a crashing endpoint would */
    @Volatile
    var truncateNextResponse = false

    val endpoint: URI

    private val group: EventLoopGroup = MultiThreadIoEventLoopGroup(1, NioIoHandler.newFactory())

    init {
        val bootstrap = ServerBootstrap().apply {
            group(group)
            channelFactory(ChannelFactory<ServerSocketChannel> { NioServerSocketChannel() })
            childHandler(object : ChannelInitializer<Channel>() {
                override fun initChannel(ch: Channel) {
                    ch.pipeline().addLast(HttpServerCodec(), HttpObjectAggregator(0x100000), Handler())
                }
            })
        }
        val port = (bootstrap.bind("127.0.0.1", 0).sync().channel().localAddress() as InetSocketAddress).port
        endpoint = URI.create("http://127.0.0.1:$port")
    }

    override fun close() {
        group.shutdownGracefully().sync()
    }

    private inner class Handler : SimpleChannelInboundHandler<FullHttpRequest>() {
        override fun channelRead0(ctx: ChannelHandlerContext, request: FullHttpRequest) {
            val content = ByteArray(request.content().readableBytes())
            request.content().getBytes(request.content().readerIndex(), content)
            val headers = request.headers().associate { it.key.lowercase() to it.value }
            val method = request.method().name()
            val path = URI.create(request.uri()).rawPath
            val key = path.substringAfter("/$bucket/", "")
            requests.add("$method $path")
            val authorization = headers["authorization"]
            // Blocks the event loop of the stub, it is enough to keep the client waiting
            gate?.await()
            if (truncateNextResponse) {
                truncateNextResponse = false
                ctx.write(DefaultHttpResponse(HttpVersion.HTTP_1_1, HttpResponseStatus.OK).also {
                    it.headers().set(HttpHeaderNames.CONTENT_LENGTH, 1000)
                })
                ctx.write(Unpooled.wrappedBuffer(ByteArray(10)))
                ctx.flush()
                ctx.close()
                return
            }
            when {
                authorization == null || !verifySignature(method, path, headers, authorization) -> {
                    error(ctx, HttpResponseStatus.FORBIDDEN, "SignatureDoesNotMatch")
                }

                headers["x-amz-content-sha256"] != SigV4Signer.sha256Hex(content) -> {
                    error(ctx, HttpResponseStatus.BAD_REQUEST, "XAmzContentSHA256Mismatch")
                }

                failingStatus != null -> {
                    error(ctx, HttpResponseStatus.valueOf(failingStatus!!), "InternalError")
                }

                method == "PUT" -> {
                    objects[key] = StoredObject(content, headers[S3Client.EXPIRES_METADATA])
                    respond(ctx, HttpResponseStatus.OK, Unpooled.EMPTY_BUFFER)
                }

                method == "GET" -> {
                    val stored = objects[key]
                    if (stored == null) {
                        error(ctx, HttpResponseStatus.NOT_FOUND, "NoSuchKey")
                    } else {
                        respond(ctx, HttpResponseStatus.OK, Unpooled.wrappedBuffer(stored.content), S3Client.EXPIRES_METADATA to stored.expires)
                    }
                }

                method == "DELETE" -> {
                    objects.remove(key)
                    respond(ctx, HttpResponseStatus.NO_CONTENT, Unpooled.EMPTY_BUFFER)
                }

                else -> {
                    error(ctx, HttpResponseStatus.METHOD_NOT_ALLOWED, "MethodNotAllowed")
                }
            }
        }
    }

    /** Recomputes the signature out of what actually reached the endpoint, like a real S3 service does */
    private fun verifySignature(method: String, path: String, headers: Map<String, String>, authorization: String): Boolean {
        val signedHeaders = Regex("SignedHeaders=([^,]+)").find(authorization)?.groupValues?.get(1)?.split(';')
            ?: return false
        val signed = sortedMapOf<String, String>()
        signedHeaders.forEach { name -> signed[name] = headers[name] ?: return false }
        return SigV4Signer(accessKey, secretKey, region).authorizationHeader(method, path, signed) == authorization
    }

    private fun error(ctx: ChannelHandlerContext, status: HttpResponseStatus, code: String) {
        val body = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>$code</Code></Error>"
        respond(ctx, status, Unpooled.copiedBuffer(body, Charsets.UTF_8))
    }

    private fun respond(ctx: ChannelHandlerContext, status: HttpResponseStatus, body: ByteBuf, vararg headers: Pair<String, String?>) {
        val response = DefaultFullHttpResponse(HttpVersion.HTTP_1_1, status, body)
        headers.forEach { (name, value) -> value?.let { response.headers().set(name, it) } }
        HttpUtil.setContentLength(response, body.readableBytes().toLong())
        HttpUtil.setKeepAlive(response, true)
        ctx.writeAndFlush(response)
    }
}
