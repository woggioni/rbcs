package net.woggioni.rbcs.server.test

import java.net.http.HttpClient
import java.net.http.HttpResponse
import javax.net.ssl.SSLException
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

        Assertions.assertThrows(SSLException::class.java) {
            client.send(request, HttpResponse.BodyHandlers.ofByteArray())
        }
    }
}
