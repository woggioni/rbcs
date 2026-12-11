package net.woggioni.rbcs.server.s3

import java.net.URI
import java.nio.charset.StandardCharsets
import java.security.MessageDigest
import java.util.HexFormat
import javax.crypto.Mac
import javax.crypto.spec.SecretKeySpec

/**
 * Computes the `Authorization` header of a request following
 * [AWS Signature Version 4](https://docs.aws.amazon.com/AmazonS3/latest/API/sig-v4-authenticating-requests.html)
 */
internal class SigV4Signer(
    private val accessKey: String,
    private val secretKey: String,
    private val region: String,
) {

    /**
     * @param headers the headers taking part in the signature, with lower case names.
     * `host`, `x-amz-date` and `x-amz-content-sha256` are mandatory
     */
    fun authorizationHeader(method: String, uri: URI, headers: Map<String, String>): String {
        require(uri.rawQuery == null) { "Query strings are not supported" }
        val amzDate = headers.getValue("x-amz-date")
        val dateStamp = amzDate.substring(0, 8)
        val signedHeaders = headers.keys.sorted()
        val canonicalRequest = buildString {
            append(method).append('\n')
            append(uri.rawPath).append('\n')
            append('\n')
            signedHeaders.forEach {
                append(it).append(':').append(headers.getValue(it).trim()).append('\n')
            }
            append('\n')
            append(signedHeaders.joinToString(";")).append('\n')
            append(headers.getValue("x-amz-content-sha256"))
        }
        val scope = "$dateStamp/$region/s3/aws4_request"
        val stringToSign = "AWS4-HMAC-SHA256\n$amzDate\n$scope\n${sha256Hex(canonicalRequest.toByteArray(StandardCharsets.UTF_8))}"
        val signingKey = hmac(
            hmac(hmac(hmac("AWS4$secretKey".toByteArray(StandardCharsets.UTF_8), dateStamp), region), "s3"),
            "aws4_request"
        )
        return "AWS4-HMAC-SHA256 Credential=$accessKey/$scope, " +
                "SignedHeaders=${signedHeaders.joinToString(";")}, " +
                "Signature=${HexFormat.of().formatHex(hmac(signingKey, stringToSign))}"
    }

    companion object {
        /** SHA-256 of an empty payload, the payload hash of every request without a body */
        const val EMPTY_SHA256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"

        fun sha256Hex(data: ByteArray) = HexFormat.of().formatHex(MessageDigest.getInstance("SHA-256").digest(data))

        private fun hmac(key: ByteArray, data: String) = Mac.getInstance("HmacSHA256").apply {
            init(SecretKeySpec(key, "HmacSHA256"))
        }.doFinal(data.toByteArray(StandardCharsets.UTF_8))
    }
}
