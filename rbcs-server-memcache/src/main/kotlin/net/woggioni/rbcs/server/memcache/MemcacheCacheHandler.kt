package net.woggioni.rbcs.server.memcache

import java.io.ByteArrayOutputStream
import java.io.ObjectInputStream
import java.io.ObjectOutputStream
import java.nio.ByteBuffer
import java.nio.channels.Channels
import java.nio.channels.ClosedChannelException
import java.nio.channels.FileChannel
import java.nio.channels.ReadableByteChannel
import java.nio.file.Files
import java.nio.file.StandardOpenOption
import java.net.InetSocketAddress
import java.time.Duration
import java.time.Instant
import java.util.concurrent.CompletableFuture
import java.util.concurrent.atomic.AtomicReference
import java.util.zip.Deflater
import java.util.zip.DeflaterOutputStream
import java.util.zip.InflaterOutputStream
import io.netty.channel.Channel as NettyChannel
import io.netty.buffer.ByteBuf
import io.netty.buffer.ByteBufAllocator
import io.netty.buffer.CompositeByteBuf
import io.netty.channel.ChannelHandlerContext
import io.netty.handler.codec.memcache.DefaultLastMemcacheContent
import io.netty.handler.codec.memcache.DefaultMemcacheContent
import io.netty.handler.codec.memcache.LastMemcacheContent
import io.netty.handler.codec.memcache.MemcacheContent
import io.netty.handler.codec.memcache.binary.BinaryMemcacheOpcodes
import io.netty.handler.codec.memcache.binary.BinaryMemcacheResponse
import io.netty.handler.codec.memcache.binary.BinaryMemcacheResponseStatus
import io.netty.handler.codec.memcache.binary.DefaultBinaryMemcacheRequest
import net.woggioni.rbcs.api.CacheHandler
import net.woggioni.rbcs.api.CacheValueMetadata
import net.woggioni.rbcs.api.exception.ContentTooLargeException
import net.woggioni.rbcs.api.message.CacheMessage
import net.woggioni.rbcs.api.message.CacheMessage.CacheContent
import net.woggioni.rbcs.api.message.CacheMessage.CacheGetRequest
import net.woggioni.rbcs.api.message.CacheMessage.CachePutRequest
import net.woggioni.rbcs.api.message.CacheMessage.CachePutResponse
import net.woggioni.rbcs.api.message.CacheMessage.CacheValueFoundResponse
import net.woggioni.rbcs.api.message.CacheMessage.CacheValueNotFoundResponse
import net.woggioni.rbcs.api.message.CacheMessage.LastCacheContent
import net.woggioni.rbcs.api.SpanHandle
import net.woggioni.rbcs.api.TelemetryController
import net.woggioni.rbcs.common.ByteBufInputStream
import net.woggioni.rbcs.common.ByteBufOutputStream
import net.woggioni.rbcs.common.RBCS.loadService
import net.woggioni.rbcs.common.RBCS.processCacheKey
import net.woggioni.rbcs.common.RBCS.toIntOrNull
import net.woggioni.rbcs.common.createLogger
import net.woggioni.rbcs.common.debug
import net.woggioni.rbcs.common.extractChunk
import net.woggioni.rbcs.common.trace
import net.woggioni.rbcs.server.memcache.client.MemcacheClient
import net.woggioni.rbcs.server.memcache.client.MemcacheRequestController
import net.woggioni.rbcs.server.memcache.client.MemcacheResponseHandler

class MemcacheCacheHandler(
    private val client: MemcacheClient,
    private val keyPrefix: String?,
    private val digestAlgorithm: String?,
    private val compressionEnabled: Boolean,
    private val compressionLevel: Int,
    private val chunkSize: Int,
    private val maxAge: Duration
) : CacheHandler() {
    companion object {
        private val log = createLogger<MemcacheCacheHandler>()

        private fun encodeExpiry(expiry: Duration): Int {
            val expirySeconds = expiry.toSeconds()
            return expirySeconds.toInt().takeIf { it.toLong() == expirySeconds }
                ?: Instant.ofEpochSecond(expirySeconds).epochSecond.toInt()
        }
    }

    private val telemetryController by lazy {
        loadService(TelemetryController::class.java).firstOrNull()
    }

    private interface InProgressRequest {

    }

    private inner class InProgressGetRequest(
        val key: String,
        private val ctx: ChannelHandlerContext
    ) : InProgressRequest {
        private val acc = ctx.alloc().compositeBuffer()
        private val chunk = ctx.alloc().compositeBuffer()
        private val outputStream = ByteBufOutputStream(chunk).let {
            if (compressionEnabled) {
                InflaterOutputStream(it)
            } else {
                it
            }
        }
        private var responseSent = false
        private var metadataSize: Int? = null

        fun write(buf: ByteBuf) {
            acc.addComponent(true, buf.retain())
            if (metadataSize == null && acc.readableBytes() >= Int.SIZE_BYTES) {
                metadataSize = acc.readInt()
            }
            metadataSize
                ?.takeIf { !responseSent }
                ?.takeIf { acc.readableBytes() >= it }
                ?.let { mSize ->
                    val metadata = ObjectInputStream(ByteBufInputStream(acc)).use {
                        acc.retain()
                        it.readObject() as CacheValueMetadata
                    }
                    log.trace(ctx) {
                        "Sending response from cache"
                    }
                    sendMessageAndFlush(ctx, CacheValueFoundResponse(key, metadata))
                    responseSent = true
                    acc.readerIndex(Int.SIZE_BYTES + mSize)
                }
            if (responseSent) {
                acc.readBytes(outputStream, acc.readableBytes())
                if (acc.readableBytes() >= chunkSize) {
                    flush(false)
                }
            }
        }

        private fun flush(last: Boolean) {
            val toSend = extractChunk(chunk, ctx.alloc())
            val msg = if (last) {
                log.trace(ctx) {
                    "Sending last chunk to client"
                }
                LastCacheContent(toSend)
            } else {
                log.trace(ctx) {
                    "Sending chunk to client"
                }
                CacheContent(toSend)
            }
            sendMessageAndFlush(ctx, msg)
        }

        fun commit() {
            acc.release()
            chunk.retain()
            outputStream.close()
            flush(true)
            chunk.release()
        }

        fun rollback() {
            acc.release()
            outputStream.close()
        }
    }

    private inner class InProgressPutRequest(
        private val ch: NettyChannel,
        metadata: CacheValueMetadata,
        val digest: ByteBuf,
        val requestController: CompletableFuture<MemcacheRequestController>,
        private val alloc: ByteBufAllocator,
        val entryKey: String,
        val memcacheSpanRef: AtomicReference<SpanHandle?>,
    ) : InProgressRequest {
        private var totalSize = 0
        private var tmpFile: FileChannel? = null
        private val accumulator = alloc.compositeBuffer()
        private val stream = ByteBufOutputStream(accumulator).let {
            if (compressionEnabled) {
                DeflaterOutputStream(it, Deflater(compressionLevel))
            } else {
                it
            }
        }

        init {
            ByteArrayOutputStream().let { baos ->
                ObjectOutputStream(baos).use {
                    it.writeObject(metadata)
                }
                val serializedBytes = baos.toByteArray()
                accumulator.writeInt(serializedBytes.size)
                accumulator.writeBytes(serializedBytes)
            }
        }

        fun write(buf: ByteBuf) {
            totalSize += buf.readableBytes()
            buf.readBytes(stream, buf.readableBytes())
            tmpFile?.let {
                flushToDisk(it, accumulator)
            }
            if (accumulator.readableBytes() > 0x100000) {
                log.debug(ch) {
                    "Entry is too big, buffering it into a file"
                }
                val opts = arrayOf(
                    StandardOpenOption.DELETE_ON_CLOSE,
                    StandardOpenOption.READ,
                    StandardOpenOption.WRITE,
                    StandardOpenOption.TRUNCATE_EXISTING
                )
                FileChannel.open(Files.createTempFile("rbcs-memcache", ".tmp"), *opts).let { fc ->
                    tmpFile = fc
                    flushToDisk(fc, accumulator)
                }
            }
        }

        private fun flushToDisk(fc: FileChannel, buf: CompositeByteBuf) {
            val chunk = extractChunk(buf, alloc)
            fc.write(chunk.nioBuffer())
            chunk.release()
        }

        fun commit(): Pair<Int, ReadableByteChannel> {
            digest.release()
            accumulator.retain()
            stream.close()
            val fileChannel = tmpFile
            return if (fileChannel != null) {
                flushToDisk(fileChannel, accumulator)
                accumulator.release()
                fileChannel.position(0)
                val fileSize = fileChannel.size().toIntOrNull() ?: let {
                    fileChannel.close()
                    throw ContentTooLargeException("Request body is too large", null)
                }
                fileSize to fileChannel
            } else {
                accumulator.readableBytes() to Channels.newChannel(ByteBufInputStream(accumulator))
            }
        }

        fun rollback() {
            stream.close()
            digest.release()
            tmpFile?.close()
        }
    }

    private val requestLock = Any()
    private var disconnected = false
    private var inProgressRequest: InProgressRequest? = null

    override fun channelRead0(ctx: ChannelHandlerContext, msg: CacheMessage) {
        when (msg) {
            is CacheGetRequest -> handleGetRequest(ctx, msg)
            is CachePutRequest -> handlePutRequest(ctx, msg)
            is LastCacheContent -> handleLastCacheContent(ctx, msg)
            is CacheContent -> handleCacheContent(ctx, msg)
            else -> ctx.fireChannelRead(msg)
        }
    }

    private fun handleGetRequest(ctx: ChannelHandlerContext, msg: CacheGetRequest) {
        log.debug(ctx) {
            "Fetching ${msg.key} from memcache"
        }
        val key = ctx.alloc().buffer().also {
            it.writeBytes(processCacheKey(msg.key, keyPrefix, digestAlgorithm))
        }
        val memcacheSpan = telemetryController?.startSpan("GET")?.apply {
            setAttribute("db.system", "memcache")
            setAttribute("db.operation.name", "GET")
            val remoteAddr = ctx.channel().remoteAddress()
            if (remoteAddr is InetSocketAddress) {
                remoteAddr.hostString?.let {
                    setAttribute("server.address", it)
                }
                setAttribute("server.port", remoteAddr.port.toLong())
            }
        }
        val responseHandler = object : MemcacheResponseHandler {
            override fun responseReceived(response: BinaryMemcacheResponse) {
                synchronized(requestLock) {
                    if (disconnected) {
                        telemetryController?.endSpan(memcacheSpan)
                        return
                    }
                    val status = response.status()
                    when (status) {
                        BinaryMemcacheResponseStatus.SUCCESS -> {
                            log.debug(ctx) {
                                "Cache hit for key ${msg.key} on memcache"
                            }
                            inProgressRequest = InProgressGetRequest(msg.key, ctx)
                        }

                        BinaryMemcacheResponseStatus.KEY_ENOENT -> {
                            log.debug(ctx) {
                                "Cache miss for key ${msg.key} on memcache"
                            }
                            telemetryController?.endSpan(memcacheSpan)
                            sendMessageAndFlush(ctx, CacheValueNotFoundResponse(msg.key))
                        }

                        else -> {
                            val ex = MemcacheException(status)
                            telemetryController?.endSpan(memcacheSpan, ex)
                            this@MemcacheCacheHandler.exceptionCaught(ctx, ex)
                        }
                    }
                }
            }

            override fun contentReceived(content: MemcacheContent) {
                synchronized(requestLock) {
                    if (disconnected) {
                        if (content is LastMemcacheContent) telemetryController?.endSpan(memcacheSpan)
                        return
                    }
                    log.trace(ctx) {
                        "${if (content is LastMemcacheContent) "Last chunk" else "Chunk"} of ${
                            content.content().readableBytes()
                        } bytes received from memcache for key ${msg.key}"
                    }
                    (inProgressRequest as? InProgressGetRequest)?.let { inProgressGetRequest ->
                        inProgressGetRequest.write(content.content())
                        if (content is LastMemcacheContent) {
                            inProgressRequest = null
                            inProgressGetRequest.commit()
                            telemetryController?.endSpan(memcacheSpan)
                        }
                    }
                }
            }

            override fun exceptionCaught(ex: Throwable) {
                telemetryController?.endSpan(memcacheSpan, ex)
                this@MemcacheCacheHandler.exceptionCaught(ctx, ex)
            }
        }
        client.sendRequest(key.retainedDuplicate(), responseHandler).whenComplete { requestHandle, ex ->
            if (ex != null) {
                key.release()
                responseHandler.exceptionCaught(ex)
            } else {
                log.trace(ctx) {
                    "Sending GET request for key ${msg.key} to memcache"
                }
                val request = DefaultBinaryMemcacheRequest(key).apply {
                    setOpcode(BinaryMemcacheOpcodes.GET)
                }
                requestHandle.sendRequest(request)
                requestHandle.sendContent(LastMemcacheContent.EMPTY_LAST_CONTENT)
            }
        }
    }

    private fun handlePutRequest(ctx: ChannelHandlerContext, msg: CachePutRequest) {
        val key = ctx.alloc().buffer().also {
            it.writeBytes(processCacheKey(msg.key, keyPrefix, digestAlgorithm))
        }
        val memcacheSpanRef = AtomicReference<SpanHandle?>(null)
        val responseHandler = object : MemcacheResponseHandler {
            override fun responseReceived(response: BinaryMemcacheResponse) {
                val status = response.status()
                when (status) {
                    BinaryMemcacheResponseStatus.SUCCESS -> {
                        log.debug(ctx) {
                            "Inserted key ${msg.key} into memcache"
                        }
                        telemetryController?.endSpan(memcacheSpanRef.get())
                        sendMessageAndFlush(ctx, CachePutResponse(msg.key))
                    }

                    else -> {
                        val ex = MemcacheException(status)
                        telemetryController?.endSpan(memcacheSpanRef.get(), ex)
                        this@MemcacheCacheHandler.exceptionCaught(ctx, ex)
                    }
                }
            }

            override fun contentReceived(content: MemcacheContent) {}

            override fun exceptionCaught(ex: Throwable) {
                telemetryController?.endSpan(memcacheSpanRef.get(), ex)
                this@MemcacheCacheHandler.exceptionCaught(ctx, ex)
            }
        }

        val requestController = client.sendRequest(key.retainedDuplicate(), responseHandler).whenComplete { _, ex ->
            ex?.let {
                this@MemcacheCacheHandler.exceptionCaught(ctx, ex)
            }
        }
        val putRequest = InProgressPutRequest(
            ctx.channel(), msg.metadata, key, requestController, ctx.alloc(), msg.key, memcacheSpanRef
        )
        synchronized(requestLock) {
            if (disconnected) {
                requestController.thenAccept { controller ->
                    controller.exceptionCaught(ClosedChannelException())
                }
                putRequest.rollback()
            } else {
                inProgressRequest = putRequest
            }
        }
    }

    private fun handleCacheContent(ctx: ChannelHandlerContext, msg: CacheContent) {
        synchronized(requestLock) {
            if (disconnected) return
            when (val request = inProgressRequest) {
                is InProgressPutRequest -> {
                    log.trace(ctx) {
                        "Received chunk of ${msg.content().readableBytes()} bytes for memcache"
                    }
                    request.write(msg.content())
                }

                is InProgressGetRequest -> {
                    msg.release()
                }
            }
        }
    }

    private fun handleLastCacheContent(ctx: ChannelHandlerContext, msg: LastCacheContent) {
        val request = synchronized(requestLock) {
            if (disconnected) return
            inProgressRequest?.also {
                if (it is InProgressPutRequest) inProgressRequest = null
            }
        }
        when (request) {
            is InProgressPutRequest -> {
                val putRequest = request
                log.trace(ctx) {
                    "Received last chunk of ${msg.content().readableBytes()} bytes for memcache"
                }
                putRequest.write(msg.content())
                val memcacheSpan = telemetryController?.startSpan("SET",
                )?.apply {
                    setAttribute("db.system", "memcache")
                    setAttribute("db.operation.name", "SET")
                    val remoteAddr = ctx.channel().remoteAddress()
                    if (remoteAddr is InetSocketAddress) {
                        remoteAddr.hostString?.let {
                            setAttribute("server.address", it)
                        }
                        setAttribute("server.port", remoteAddr.port.toLong())
                    }
                }
                putRequest.memcacheSpanRef.set(memcacheSpan)
                val key = putRequest.digest.retainedDuplicate()
                val (payloadSize, payloadSource) = putRequest.commit()
                val extras = ctx.alloc().buffer(8, 8)
                extras.writeInt(0)
                extras.writeInt(encodeExpiry(maxAge))
                val totalBodyLength = putRequest.digest.readableBytes() + extras.readableBytes() + payloadSize
                log.trace(ctx) {
                    "Trying to send SET request to memcache"
                }
                putRequest.requestController.whenComplete { requestController, ex ->
                    if (ex == null) {
                        val remoteAddr = requestController.channel.remoteAddress()
                        if (remoteAddr is InetSocketAddress) {
                            remoteAddr.hostString?.let { memcacheSpan?.setAttribute("server.address", it) }
                            memcacheSpan?.setAttribute("server.port", remoteAddr.port.toLong())
                        }
                        log.trace(ctx) {
                            "Sending SET request to memcache"
                        }
                        requestController.sendRequest(DefaultBinaryMemcacheRequest().apply {
                            setOpcode(BinaryMemcacheOpcodes.SET)
                            setKey(key)
                            setExtras(extras)
                            setTotalBodyLength(totalBodyLength)
                        })
                        log.trace(ctx) {
                            "Sending request payload to memcache"
                        }
                        payloadSource.use { source ->
                            val bb = ByteBuffer.allocate(chunkSize)
                            while (true) {
                                val read = source.read(bb)
                                bb.limit()
                                if (read >= 0 && bb.position() < chunkSize && bb.hasRemaining()) {
                                    continue
                                }
                                val chunk = ctx.alloc().buffer(chunkSize)
                                bb.flip()
                                chunk.writeBytes(bb)
                                bb.clear()
                                log.trace(ctx) {
                                    "Sending ${chunk.readableBytes()} bytes chunk to memcache"
                                }
                                if (read < 0) {
                                    requestController.sendContent(DefaultLastMemcacheContent(chunk))
                                    break
                                } else {
                                    requestController.sendContent(DefaultMemcacheContent(chunk))
                                }
                            }
                        }
                    } else {
                        payloadSource.close()
                    }
                }
            }
        }
    }

    private fun rollbackRequest(cause: Throwable, disconnect: Boolean = false) {
        val request = synchronized(requestLock) {
            if (disconnect) disconnected = true
            inProgressRequest.also { inProgressRequest = null }
        }
        when (request) {
            is InProgressPutRequest -> {
                request.requestController.thenAccept { controller ->
                    controller.exceptionCaught(cause)
                }
                request.rollback()
            }

            is InProgressGetRequest -> request.rollback()
        }
    }

    override fun channelInactive(ctx: ChannelHandlerContext) {
        rollbackRequest(ClosedChannelException(), true)
        super.channelInactive(ctx)
    }

    override fun exceptionCaught(ctx: ChannelHandlerContext, cause: Throwable) {
        rollbackRequest(cause)
        super.exceptionCaught(ctx, cause)
    }
}