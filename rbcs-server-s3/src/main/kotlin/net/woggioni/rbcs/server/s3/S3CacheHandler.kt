package net.woggioni.rbcs.server.s3

import io.netty.buffer.ByteBuf
import io.netty.channel.ChannelHandlerContext
import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.IOException
import java.io.InputStream
import java.io.ObjectInputStream
import java.io.ObjectOutputStream
import java.io.OutputStream
import java.net.http.HttpResponse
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
import java.util.zip.Deflater
import java.util.zip.DeflaterOutputStream
import java.util.zip.InflaterInputStream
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
import net.woggioni.rbcs.common.RBCS.processCacheKey
import net.woggioni.rbcs.common.createLogger
import net.woggioni.rbcs.common.debug

/**
 * S3 exchanges are blocking and run on a virtual thread per request, the handler itself lives on the event loop
 */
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
    }

    private interface InProgressRequest {
        /** Called when the request has to be abandoned, it has to unblock the thread waiting on S3 */
        fun cancel()
    }

    private abstract inner class S3Request(val ctx: ChannelHandlerContext) : InProgressRequest {
        @Volatile
        private var worker: Thread? = null
        protected var responseStarted = false

        /** Runs [block] on a virtual thread and funnels its failures to the client */
        protected fun startWorker(key: String, block: () -> Unit) {
            val thread = Thread.ofVirtual().name("rbcs-s3-request").unstarted {
                try {
                    block()
                } catch (_: InterruptedException) {
                    // The request was cancelled
                } catch (ex: IOException) {
                    fail(CacheException("S3 request for key $key failed", ex))
                } catch (ex: Throwable) {
                    fail(ex)
                } finally {
                    clear()
                }
            }
            worker = thread
            thread.start()
        }

        protected abstract fun abandon()

        protected fun fail(ex: Throwable) {
            if (isDisconnected()) {
                log.debug(ctx) {
                    "Discarding failure of ${ex.javaClass.name} because the client is disconnecting: ${ex.message}"
                }
            } else if (responseStarted) {
                // The response headers are already gone, the best that can be done is cutting the response short
                log.debug(ctx) {
                    "Closing the connection because the S3 exchange failed: ${ex.message}"
                }
                ctx.close()
            } else {
                this@S3CacheHandler.exceptionCaught(ctx, ex)
            }
        }

        private fun clear() {
            synchronized(requestLock) {
                if (inProgressRequest === this) inProgressRequest = null
            }
        }

        override fun cancel() {
            abandon()
            worker?.takeUnless { it === Thread.currentThread() }?.interrupt()
        }
    }

    private inner class InProgressGetRequest(
        val key: String,
        val objectKey: String,
        ctx: ChannelHandlerContext,
    ) : S3Request(ctx) {
        @Volatile
        private var body: InputStream? = null

        fun start() = startWorker(key) {
            val response = client.get(objectKey)
            if (response == null) {
                log.debug(ctx) {
                    "Cache miss for key $key on S3"
                }
                sendMessageAndFlush(ctx, CacheValueNotFoundResponse(key))
            } else {
                try {
                    send(response)
                } finally {
                    response.body().close()
                }
            }
        }

        private fun send(response: HttpResponse<InputStream>) {
            synchronized(requestLock) {
                if (disconnected) return
                body = response.body()
            }
            if (isExpired(response)) {
                log.debug(ctx) {
                    "Discarding expired entry $key from S3"
                }
                runCatching { client.delete(objectKey) }.onFailure { ex ->
                    log.debug(ctx) {
                        "Failed to delete expired entry $key from S3: ${ex.message}"
                    }
                }
                sendMessageAndFlush(ctx, CacheValueNotFoundResponse(key))
                return
            }
            val source = if (compressionEnabled) InflaterInputStream(response.body()) else response.body()
            val metadata = readMetadata(source)
            responseStarted = true
            sendMessageAndFlush(ctx, CacheValueFoundResponse(key, metadata))
            while (true) {
                val buf = ctx.alloc().heapBuffer(chunkSize)
                val read = try {
                    buf.writeBytes(source, chunkSize)
                } catch (ex: IOException) {
                    buf.release()
                    throw ex
                }
                sendMessageAndFlush(ctx, if (read < 0) LastCacheContent(buf) else CacheContent(buf))
                if (read < 0) break
            }
        }

        private fun isExpired(response: HttpResponse<InputStream>) =
            response.headers().firstValue(S3Client.EXPIRES_METADATA).orElse(null)
                ?.let(Instant::parse)
                ?.let(Instant.now()::isAfter) ?: false

        /**
         * The body starts with the length of the serialized metadata, the payload follows,
         * compression applies to the whole of it
         */
        private fun readMetadata(source: InputStream): CacheValueMetadata {
            val size = source.readNBytes(Int.SIZE_BYTES)
            val metadataSize = if (size.size == Int.SIZE_BYTES) ByteBuffer.wrap(size).int else -1
            if (metadataSize !in 1..MAX_METADATA_SIZE) throw CacheException("Corrupt entry $key in S3: invalid metadata header")
            val bytes = source.readNBytes(metadataSize)
            if (bytes.size < metadataSize) throw CacheException("Corrupt entry $key in S3: truncated metadata")
            return ObjectInputStream(ByteArrayInputStream(bytes)).use { it.readObject() as CacheValueMetadata }
        }

        override fun abandon() {
            body?.close()
        }
    }

    private inner class InProgressPutRequest(
        val key: String,
        ctx: ChannelHandlerContext,
        metadata: CacheValueMetadata,
    ) : S3Request(ctx) {
        private val path = Files.createTempFile("rbcs-server-s3", ".tmp")
        private val digest = MessageDigest.getInstance("SHA-256")
        private val channel = FileChannel.open(path, StandardOpenOption.READ, StandardOpenOption.WRITE)
        private val stream: OutputStream = Channels.newOutputStream(channel).let {
            val hashing = DigestOutputStream(it, digest)
            if (compressionEnabled) DeflaterOutputStream(hashing, Deflater(compressionLevel)) else hashing
        }

        init {
            val bytes = ByteArrayOutputStream().let { baos ->
                ObjectOutputStream(baos).use { it.writeObject(metadata) }
                baos.toByteArray()
            }
            stream.write(ByteBuffer.allocate(Int.SIZE_BYTES).putInt(bytes.size).array())
            stream.write(bytes)
        }

        fun write(buf: ByteBuf) = buf.readBytes(stream, buf.readableBytes())

        fun upload(objectKey: String) {
            // Only the stream is finished: closing it would delete the temporary file before it is uploaded
            (stream as? DeflaterOutputStream)?.finish()
            val payloadHash = HexFormat.of().formatHex(digest.digest())
            startWorker(key) {
                try {
                    client.put(objectKey, channel, payloadHash, Instant.now().plus(maxAge))
                    log.debug(ctx) {
                        "Stored key $key in S3"
                    }
                    sendMessageAndFlush(ctx, CachePutResponse(key))
                } finally {
                    close()
                }
            }
        }

        override fun abandon() = close()

        private fun close() {
            synchronized(stream) {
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
    private var disconnected = false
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
        if (track(request)) request.start()
    }

    private fun handlePutRequest(ctx: ChannelHandlerContext, msg: CachePutRequest) {
        val request = InProgressPutRequest(msg.key, ctx, msg.metadata)
        if (!track(request)) request.cancel()
    }

    private fun handleCacheContent(msg: CacheContent) {
        synchronized(requestLock) {
            (inProgressRequest as? InProgressPutRequest)
        }?.write(msg.content())
    }

    private fun handleLastCacheContent(msg: LastCacheContent) {
        val request = synchronized(requestLock) {
            if (disconnected) null else inProgressRequest as? InProgressPutRequest
        } ?: return
        request.write(msg.content())
        request.upload(objectKey(request.key))
    }

    private fun objectKey(key: String): String {
        val cacheKey = digestAlgorithm?.let { HexFormat.of().formatHex(processCacheKey(key, null, it)) } ?: key
        return keyPrefix?.let { "$it/$cacheKey" } ?: cacheKey
    }

    private fun track(request: InProgressRequest): Boolean = synchronized(requestLock) {
        if (disconnected) {
            false
        } else {
            inProgressRequest = request
            true
        }
    }

    private fun isDisconnected() = synchronized(requestLock) { disconnected }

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

    override fun exceptionCaught(ctx: ChannelHandlerContext, cause: Throwable) {
        rollbackRequest()
        super.exceptionCaught(ctx, cause)
    }
}
