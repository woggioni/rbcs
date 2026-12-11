package net.woggioni.rbcs.server.s3

import java.io.InputStream
import java.net.URI
import java.net.http.HttpClient
import java.net.http.HttpRequest
import java.net.http.HttpResponse
import java.nio.channels.Channels
import java.nio.channels.FileChannel
import java.nio.charset.StandardCharsets
import java.time.Duration
import java.time.Instant
import java.time.ZoneOffset
import java.time.ZonedDateTime
import java.time.format.DateTimeFormatter
import java.util.Locale
import java.util.concurrent.CompletableFuture
import net.woggioni.rbcs.api.AsyncCloseable
import net.woggioni.rbcs.api.exception.CacheException

/**
 * Minimal S3 client covering the object operations needed by the cache,
 * every request is signed with AWS Signature Version 4
 */
class S3Client(
    private val endpoint: URI?,
    private val bucket: String,
    private val region: String,
    accessKey: String,
    secretKey: String,
) : AsyncCloseable {

    private val signer = SigV4Signer(accessKey, secretKey, region)

    private val httpClient = HttpClient.newBuilder()
        .version(HttpClient.Version.HTTP_1_1)
        .followRedirects(HttpClient.Redirect.NEVER)
        .connectTimeout(CONNECT_TIMEOUT)
        .build()

    /** Requests go to the bucket's virtual host on AWS and to `<endpoint>/<bucket>` on a custom endpoint */
    private val baseUri = endpoint?.toString()?.trimEnd('/')
        ?: "https://$bucket.s3.$region.amazonaws.com"

    /** Returns the response with the object as its body, null when the object doesn't exist */
    fun get(key: String): HttpResponse<InputStream>? {
        val response = send("GET", key, HttpRequest.BodyPublishers.noBody(), SigV4Signer.EMPTY_SHA256)
        if (response.statusCode() == 404) {
            response.body().close()
            return null
        }
        if (response.statusCode() !in 200..299) {
            try {
                ensureSuccess(response, "GET", key)
            } finally {
                response.body().close()
            }
        }
        return response
    }

    fun put(key: String, content: FileChannel, payloadHash: String, expires: Instant) {
        val metadata = mapOf(EXPIRES_METADATA to expires.toString())
        // The content length is provided explicitly, S3 doesn't accept chunked uploads
        val body = HttpRequest.BodyPublishers.fromPublisher(
            HttpRequest.BodyPublishers.ofInputStream { Channels.newInputStream(content.position(0)) },
            content.size()
        )
        val response = send("PUT", key, body, payloadHash, metadata)
        try {
            ensureSuccess(response, "PUT", key)
        } finally {
            response.body().close()
        }
    }

    fun delete(key: String) {
        val response = send("DELETE", key, HttpRequest.BodyPublishers.noBody(), SigV4Signer.EMPTY_SHA256)
        try {
            ensureSuccess(response, "DELETE", key)
        } finally {
            response.body().close()
        }
    }

    override fun asyncClose(): CompletableFuture<Void> = CompletableFuture.runAsync { httpClient.close() }

    private fun send(
        method: String,
        key: String,
        body: HttpRequest.BodyPublisher,
        payloadHash: String,
        metadata: Map<String, String> = emptyMap(),
    ): HttpResponse<InputStream> =
        httpClient.send(request(method, key, body, payloadHash, metadata), HttpResponse.BodyHandlers.ofInputStream())

    private fun request(
        method: String,
        key: String,
        body: HttpRequest.BodyPublisher,
        payloadHash: String,
        metadata: Map<String, String>,
    ): HttpRequest {
        val objectPath = if (endpoint == null) "/${encodeKey(key)}" else "/$bucket/${encodeKey(key)}"
        val uri = URI.create("$baseUri$objectPath")
        val headers = sortedMapOf(
            "host" to hostHeader(uri),
            "x-amz-date" to AMZ_DATE_FORMAT.format(ZonedDateTime.now(ZoneOffset.UTC)),
            "x-amz-content-sha256" to payloadHash,
        ).apply { putAll(metadata) }
        return HttpRequest.newBuilder(uri)
            .version(HttpClient.Version.HTTP_1_1)
            .method(method, body)
            .apply { metadata.forEach { (name, value) -> header(name, value) } }
            .header("x-amz-date", headers.getValue("x-amz-date"))
            .header("x-amz-content-sha256", payloadHash)
            .header("Authorization", signer.authorizationHeader(method, uri, headers))
            .build()
    }

    // Same rendering as the Host header the JDK HttpClient sends, the default port of the scheme is left out
    private fun hostHeader(uri: URI): String {
        val port = uri.port
        val defaultPort = port == -1 ||
                (uri.scheme == "https" && port == 443) ||
                (uri.scheme == "http" && port == 80)
        return if (defaultPort) uri.host else "${uri.host}:$port"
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

    /** @throws CacheException when S3 didn't accept the request */
    private fun ensureSuccess(response: HttpResponse<InputStream>, method: String, key: String) {
        val status = response.statusCode()
        if (status !in 200..299) {
            val error = response.body().readNBytes(ERROR_BODY_LIMIT).toString(StandardCharsets.UTF_8)
            throw CacheException("S3 rejected $method of object '$key' with status $status: $error")
        }
    }

    companion object {
        const val EXPIRES_METADATA = "x-amz-meta-expires"

        private val CONNECT_TIMEOUT = Duration.ofSeconds(10)
        private val AMZ_DATE_FORMAT = DateTimeFormatter.ofPattern("yyyyMMdd'T'HHmmss'Z'", Locale.ROOT).withZone(ZoneOffset.UTC)
        private const val ERROR_BODY_LIMIT = 1024
    }
}
