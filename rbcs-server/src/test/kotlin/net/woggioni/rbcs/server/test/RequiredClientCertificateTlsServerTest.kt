package net.woggioni.rbcs.server.test

import java.io.IOException
import java.net.http.HttpClient
import java.net.http.HttpResponse
import javax.net.ssl.SSLHandshakeException
import net.woggioni.rbcs.api.Configuration
import org.junit.jupiter.api.Assertions
import org.junit.jupiter.api.Test

class RequiredClientCertificateTlsServerTest : AbstractTlsServerTest() {

    override val users = listOf(
        Configuration.User("", null, setOf(readersGroup), null),
    )

    override val requireClientCertificate = true

    @Test
    fun getWithoutClientCertificate() {
        val (key, _) = keyValuePair
        val client: HttpClient = getHttpClient(null)
        val request = newRequestBuilder(key).GET().build()

        val exception = Assertions.assertThrows(IOException::class.java) {
            client.send(request, HttpResponse.BodyHandlers.ofByteArray())
        }
        Assertions.assertTrue(exception.causeChain().any { it is SSLHandshakeException })
    }

    private fun Throwable.causeChain(): Sequence<Throwable> =
        generateSequence(this) { it.cause }
}
