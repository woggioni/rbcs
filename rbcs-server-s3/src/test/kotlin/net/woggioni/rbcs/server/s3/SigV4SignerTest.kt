package net.woggioni.rbcs.server.s3

import java.net.URI
import org.junit.jupiter.api.Assertions
import org.junit.jupiter.api.Test

class SigV4SignerTest {

    @Test
    fun matchesTheExampleOfTheAwsDocumentation() {
        // The keys and the expected signature are the ones of the worked example in the AWS S3 developer guide
        val signer = SigV4Signer("AKIAIOSFODNN7EXAMPLE", "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY", "us-east-1")
        val result = signer.authorizationHeader(
            "GET",
            URI.create("https://examplebucket.s3.amazonaws.com/test.txt"),
            mapOf(
                "host" to "examplebucket.s3.amazonaws.com",
                "range" to "bytes=0-9",
                "x-amz-content-sha256" to SigV4Signer.EMPTY_SHA256,
                "x-amz-date" to "20130524T000000Z",
            )
        )
        Assertions.assertEquals(
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, " +
                    "SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, " +
                    "Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41",
            result
        )
    }
}
