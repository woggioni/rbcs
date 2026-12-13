package net.woggioni.rbcs.server.s3

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.IOException
import java.io.ObjectInputStream
import java.io.ObjectOutputStream
import java.io.OutputStream
import java.nio.ByteBuffer
import java.nio.channels.Channels
import java.nio.channels.FileChannel
import java.nio.file.Files
import java.nio.file.StandardOpenOption
import java.security.DigestOutputStream
import java.security.MessageDigest
import java.time.Duration
import java.time.Instant
import java.util.HexFormat
import java.util.concurrent.atomic.AtomicBoolean
import java.util.zip.Deflater
import java.util.zip.DeflaterOutputStream
import java.util.zip.InflaterOutputStream
import io.netty.buffer.ByteBuf
import io.netty.channel.Channel
import io.netty.channel.ChannelHandlerContext
import io.netty.handler.codec.http.HttpContent
import io.netty.handler.codec.http.HttpHeaderNames
import io.netty.handler.codec.http.HttpMethod
import io.netty.handler.codec.http.HttpObject
import io.netty.handler.codec.http.HttpResponse
import io.netty.handler.codec.http.HttpResponseStatus
import io.netty.handler.codec.http.LastHttpContent
import io.netty.handler.stream.ChunkedNioFile
import io.netty.util.ReferenceCountUtil
import net.woggioni.rbcs.api.CacheHandler
import net.woggioni.rbcs.api.CacheValueMetadata
import net.woggioni.rbcs.api.exception.CacheException
import net.woggioni.rbcs.api.message.CacheMessage
import net.woggioni.rbcs.api.message.CacheMessage.CacheContent
import net.woggioni.rbcs.api.message.CacheMessage.CacheGetRequest
import net.woggioni.rbcs.api.message.CacheMessage.CachePutRequest
import net.woggioni.rbcs.api.message.CacheMessage.CachePutResponse
import net.woggioni.rbcs.api.message.CacheMessage.CacheValueFoundResponse
import net.woggioni.rbcs.api.message.CacheMessage.CacheValueNotFoundResponse
import net.woggioni.rbcs.api.message.CacheMessage.LastCacheContent
import net.woggioni.rbcs.common.ByteBufOutputStream
import net.woggioni.rbcs.common.RBCS.processCacheKey
import net.woggioni.rbcs.common.createLogger
import net.woggioni.rbcs.common.debug
import net.woggioni.rbcs.common.extractChunk
import net.woggioni.rbcs.common.warn
import net.woggioni.rbcs.server.s3.client.S3Client
import net.woggioni.rbcs.server.s3.client.S3ResponseHandler
import net.woggioni.rbcs.server.s3.client.send

class S3CacheHandler(
    private val client: S3Client,
    private val keyPrefix: String?,
    private val digestAlgorithm: String?,
    private val compressionEnabled: Boolean,
    private val compressionLevel: Int,
    private val chunkSize: Int,
    private val maxAge: Duration,
) : CacheHandler() {
    companion object {
        private val log = createLogger<S3CacheHandler>()

        private const val MAX_METADATA_SIZE = 0x10000
        private const val ERROR_BODY_LIMIT = 1024
    }

    /**
     * A single exchange with S3. Its events can come from the event loop of the pooled connection,
     * which isn't necessarily the one of the client
     */
    private abstract inner class InProgressRequest(val ctx: ChannelHandlerContext) : S3ResponseHandler {
        @Volatile
        var s3Channel: Channel? = null
        protected var status: HttpResponseStatus? = null
        protected var finished = false
        protected var responseStarted = false
        protected val error = ByteArrayOutputStream()

        /** Releases what the request is holding, besides its connection to S3 */
        protected abstract fun release()

        protected fun detach() {
            synchronized(requestLock) {
                if (inProgressRequest === this) inProgressRequest = null
            }
        }

        fun cancel() {
            s3Channel?.close()
            release()
        }

        /** Acquires a connection and writes the request to it, unless the request is already over */
        protected fun exchange(write: (Channel) -> Unit) {
            client.send(this).whenComplete { channel, ex ->
                synchronized(requestLock) {
                    if (ex != null) {
                        exceptionCaught(ex)
                    } else if (finished || disconnected) {
                        channel.close()
                    } else {
                        s3Channel = channel
                        if (!ctx.channel().isWritable) channel.config().isAutoRead = false
                        try {
                            write(channel)
                        } catch (ioEx: IOException) {
                            exceptionCaught(ioEx)
                        }
                    }
                }
            }
        }

        /**
         * Pauses or resumes the reading of the response. It runs on the event loop of the connection, so that
         * it can't land after the connection went back to the pool with its reading restored
         */
        fun setReadingEnabled(enabled: Boolean) {
            val channel = synchronized(requestLock) {
                if (finished) null else s3Channel
            } ?: return
            channel.eventLoop().execute {
                synchronized(requestLock) {
                    if (!finished) channel.config().isAutoRead = enabled
                }
            }
        }

        /** Forwards the failure to the client, or cuts the response short when its head is already gone */
        protected fun fail(ex: Throwable) {
            if (responseStarted) {
                log.debug(ctx) {
                    "Closing the connection because the S3 exchange failed: ${ex.message}"
                }
                release()
                detach()
                ctx.close()
            } else {
                this@S3CacheHandler.exceptionCaught(ctx, ex)
            }
        }

        /** Keeps the beginning of an error response, to tell the client what went wrong */
        protected fun collectError(buf: ByteBuf) {
            val length = minOf(buf.readableBytes(), ERROR_BODY_LIMIT - error.size())
            if (length > 0) buf.readBytes(error, length)
        }

        protected fun isSuccess() = status?.code() in 200..299

        override fun exceptionCaught(ex: Throwable) {
            synchronized(requestLock) {
                if (finished || disconnected) return
                finished = true
                try {
                    fail(ex)
                } finally {
                    release()
                    detach()
                }
            }
        }
    }

    private inner class InProgressGetRequest(
        val key: String,
        val objectKey: String,
        ctx: ChannelHandlerContext,
    ) : InProgressRequest(ctx) {
        /** Decompressed payload waiting to be sent to the client */
        private val pending = ctx.alloc().compositeBuffer()
        private val decompressor: OutputStream = ByteBufOutputStream(pending).let {
            if (compressionEnabled) InflaterOutputStream(it) else it
        }
        private val header = ByteArrayOutputStream()
        private var metadata: CacheValueMetadata? = null

        fun start() = exchange { channel ->
            channel.send(client.buildRequest(HttpMethod.GET, objectKey, SigV4Signer.EMPTY_SHA256)) { ex ->
                exceptionCaught(ex)
            }
        }

        override fun responseReceived(response: HttpObject) {
            synchronized(requestLock) {
                if (finished || disconnected) {
                    ReferenceCountUtil.release(response)
                    return
                }
                if (response is HttpResponse) receiveHead(response)
                if (response is HttpContent) receiveContent(response)
            }
        }

        private fun receiveHead(head: HttpResponse) {
            status = head.status()
            val expires = head.headers()[S3Client.EXPIRES_METADATA]
            if (status == HttpResponseStatus.OK && expires != null && Instant.now().isAfter(Instant.parse(expires))) {
                log.debug(ctx) {
                    "Discarding expired entry $key from S3"
                }
                finished = true
                release()
                detach()
                sendMessageAndFlush(ctx, CacheValueNotFoundResponse(key))
                delete(key, objectKey)
                // The body isn't worth downloading, closing the connection ends the exchange
                s3Channel?.close()
            }
        }

        private fun receiveContent(content: HttpContent) {
            if (finished) {
                content.release()
                return
            }
            try {
                val buf = content.content()
                when (status) {
                    HttpResponseStatus.NOT_FOUND -> buf.skipBytes(buf.readableBytes())
                    HttpResponseStatus.OK -> receiveBody(buf)
                    else -> collectError(buf)
                }
            } finally {
                content.release()
            }
            if (!finished && content is LastHttpContent) complete()
        }

        private fun receiveBody(buf: ByteBuf) {
            if (metadata == null) {
                val bytes = ByteArray(buf.readableBytes())
                buf.readBytes(bytes)
                header.write(bytes)
                parseHeader()
            } else {
                buf.readBytes(decompressor, buf.readableBytes())
                flush(false)
            }
        }

        /** The object starts with the length of the serialized metadata, the payload follows */
        private fun parseHeader() {
            val bytes = header.toByteArray()
            if (bytes.size < Int.SIZE_BYTES) return
            val metadataSize = ByteBuffer.wrap(bytes).int
            if (metadataSize !in 1..MAX_METADATA_SIZE) {
                discard("invalid metadata header")
                return
            }
            if (bytes.size < Int.SIZE_BYTES + metadataSize) return
            val parsed = try {
                ObjectInputStream(ByteArrayInputStream(bytes, Int.SIZE_BYTES, metadataSize)).readObject() as CacheValueMetadata
            } catch (ex: Exception) {
                discard("unreadable metadata")
                return
            }
            metadata = parsed
            responseStarted = true
            sendMessageAndFlush(ctx, CacheValueFoundResponse(key, parsed))
            decompressor.write(bytes, Int.SIZE_BYTES + metadataSize, bytes.size - Int.SIZE_BYTES - metadataSize)
            flush(false)
        }

        private fun flush(last: Boolean) {
            if (!last && pending.readableBytes() < chunkSize) return
            val toSend = extractChunk(pending, ctx.alloc())
            sendMessageAndFlush(ctx, if (last) LastCacheContent(toSend) else CacheContent(toSend))
        }

        private fun complete() {
            finished = true
            try {
                when (status) {
                    HttpResponseStatus.NOT_FOUND -> {
                        log.debug(ctx) {
                            "Cache miss for key $key on S3"
                        }
                        sendMessageAndFlush(ctx, CacheValueNotFoundResponse(key))
                    }

                    HttpResponseStatus.OK -> {
                        if (metadata == null) {
                            discard("the object carries no metadata")
                        } else {
                            // Closing the decompressor releases the buffer, hence the extra retain
                            pending.retain()
                            decompressor.close()
                            flush(true)
                            pending.release()
                        }
                    }

                    else -> fail(CacheException("S3 rejected GET of object '$objectKey' with status $status: $error"))
                }
            } finally {
                release()
                detach()
            }
        }

        /** A damaged entry counts as a miss, the client will simply store it again */
        private fun discard(reason: String) {
            log.warn(ctx) {
                "Discarding entry $key from S3: $reason"
            }
            finished = true
            release()
            detach()
            sendMessageAndFlush(ctx, CacheValueNotFoundResponse(key))
            // Nothing else is worth reading, closing the connection ends the exchange
            s3Channel?.close()
        }

        override fun release() {
            if (pending.refCnt() > 0) {
                try {
                    decompressor.close()
                } catch (_: IOException) {
                }
            }
        }
    }

    private inner class InProgressPutRequest(
        val key: String,
        val objectKey: String,
        ctx: ChannelHandlerContext,
        metadata: CacheValueMetadata,
    ) : InProgressRequest(ctx) {
        private val path = Files.createTempFile("rbcs-server-s3", ".tmp")
        private val fileChannel = FileChannel.open(path, StandardOpenOption.READ, StandardOpenOption.WRITE)
        private val digest = MessageDigest.getInstance("SHA-256")
        private val hashing = DigestOutputStream(Channels.newOutputStream(fileChannel), digest)
        private val stream: OutputStream = if (compressionEnabled) DeflaterOutputStream(hashing, Deflater(compressionLevel)) else hashing
        private val closed = AtomicBoolean()

        init {
            val bytes = ByteArrayOutputStream().let { baos ->
                ObjectOutputStream(baos).use { it.writeObject(metadata) }
                baos.toByteArray()
            }
            // The metadata is stored in the clear ahead of the payload, the same layout as the redis backend
            hashing.write(ByteBuffer.allocate(Int.SIZE_BYTES).putInt(bytes.size).array())
            hashing.write(bytes)
        }

        fun write(buf: ByteBuf) = buf.readBytes(stream, buf.readableBytes())

        fun upload() {
            // The upload reads from the same channel, so the stream is only finished and not closed
            (stream as? DeflaterOutputStream)?.finish()
            val payloadHash = HexFormat.of().formatHex(digest.digest())
            val metadata = mapOf(S3Client.EXPIRES_METADATA to Instant.now().plus(maxAge).toString())
            exchange { channel ->
                val request = client.buildRequest(HttpMethod.PUT, objectKey, payloadHash, metadata)
                request.headers().set(HttpHeaderNames.CONTENT_LENGTH, fileChannel.size())
                channel.send(request, ChunkedNioFile(fileChannel, chunkSize)) { ex ->
                    exceptionCaught(ex)
                }
            }
        }

        override fun responseReceived(response: HttpObject) {
            synchronized(requestLock) {
                if (finished || disconnected) {
                    ReferenceCountUtil.release(response)
                    return
                }
                if (response is HttpResponse) status = response.status()
                if (response is HttpContent) {
                    try {
                        if (!isSuccess()) collectError(response.content())
                    } finally {
                        response.release()
                    }
                }
                if (response is LastHttpContent) complete()
            }
        }

        private fun complete() {
            finished = true
            try {
                if (!isSuccess()) {
                    fail(CacheException("S3 rejected PUT of object '$objectKey' with status $status: $error"))
                } else {
                    log.debug(ctx) {
                        "Stored key $key in S3"
                    }
                    sendMessageAndFlush(ctx, CachePutResponse(key))
                }
            } finally {
                release()
                detach()
            }
        }

        override fun release() {
            if (closed.compareAndSet(false, true)) {
                try {
                    stream.close()
                } catch (_: IOException) {
                }
                try {
                    Files.deleteIfExists(path)
                } catch (_: IOException) {
                }
            }
        }
    }

    private val requestLock = Any()
    @Volatile
    private var disconnected = false
    @Volatile
    private var inProgressRequest: InProgressRequest? = null

    override fun channelRead0(ctx: ChannelHandlerContext, msg: CacheMessage) {
        when (msg) {
            is CacheGetRequest -> handleGetRequest(ctx, msg)
            is CachePutRequest -> handlePutRequest(ctx, msg)
            is LastCacheContent -> handleLastCacheContent(msg)
            is CacheContent -> handleCacheContent(msg)
            else -> ctx.fireChannelRead(msg)
        }
    }

    private fun handleGetRequest(ctx: ChannelHandlerContext, msg: CacheGetRequest) {
        log.debug(ctx) {
            "Fetching ${msg.key} from S3"
        }
        val request = InProgressGetRequest(msg.key, objectKey(msg.key), ctx)
        if (track(request)) request.start() else request.cancel()
    }

    private fun handlePutRequest(ctx: ChannelHandlerContext, msg: CachePutRequest) {
        val request = InProgressPutRequest(msg.key, objectKey(msg.key), ctx, msg.metadata)
        if (!track(request)) request.cancel()
    }

    private fun handleCacheContent(msg: CacheContent) {
        synchronized(requestLock) {
            if (disconnected) null else inProgressRequest as? InProgressPutRequest
        }?.write(msg.content())
    }

    private fun handleLastCacheContent(msg: LastCacheContent) {
        val request = synchronized(requestLock) {
            if (disconnected) null else inProgressRequest as? InProgressPutRequest
        } ?: return
        request.write(msg.content())
        request.upload()
    }

    private fun objectKey(key: String): String {
        val cacheKey = digestAlgorithm?.let { HexFormat.of().formatHex(processCacheKey(key, null, it)) } ?: key
        return keyPrefix?.let { "$it/$cacheKey" } ?: cacheKey
    }

    private fun track(request: InProgressRequest) = synchronized(requestLock) {
        if (disconnected) {
            false
        } else {
            inProgressRequest = request
            true
        }
    }

    /** Best effort removal of an expired entry, unread expired entries are left to a lifecycle rule of the bucket */
    private fun delete(key: String, objectKey: String) {
        val responseHandler = object : S3ResponseHandler {
            override fun responseReceived(response: HttpObject) {
                ReferenceCountUtil.release(response)
            }

            override fun exceptionCaught(ex: Throwable) {
                log.debug {
                    "Failed to delete expired entry $key from S3: ${ex.message}"
                }
            }
        }
        client.send(responseHandler).whenComplete { channel, ex ->
            if (ex != null) {
                responseHandler.exceptionCaught(ex)
            } else {
                val request = client.buildRequest(HttpMethod.DELETE, objectKey, SigV4Signer.EMPTY_SHA256)
                channel.send(request) { ex -> responseHandler.exceptionCaught(ex) }
            }
        }
    }

    private fun rollbackRequest(disconnect: Boolean = false) {
        val request = synchronized(requestLock) {
            if (disconnect) disconnected = true
            inProgressRequest.also { inProgressRequest = null }
        }
        request?.cancel()
    }

    override fun channelInactive(ctx: ChannelHandlerContext) {
        rollbackRequest(true)
        super.channelInactive(ctx)
    }

    override fun channelWritabilityChanged(ctx: ChannelHandlerContext) {
        // S3 has to stop pushing data while it would only pile up in the outbound buffer of a slow client
        inProgressRequest?.setReadingEnabled(ctx.channel().isWritable)
        super.channelWritabilityChanged(ctx)
    }

    override fun exceptionCaught(ctx: ChannelHandlerContext, cause: Throwable) {
        rollbackRequest()
        super.exceptionCaught(ctx, cause)
    }
}
