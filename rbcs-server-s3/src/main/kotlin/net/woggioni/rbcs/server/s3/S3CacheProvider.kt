package net.woggioni.rbcs.server.s3

import java.net.URI
import java.time.Duration
import net.woggioni.rbcs.api.CacheProvider
import net.woggioni.rbcs.api.exception.ConfigurationException
import net.woggioni.rbcs.common.RBCS
import net.woggioni.rbcs.common.Xml
import net.woggioni.rbcs.common.Xml.Companion.renderAttribute
import org.w3c.dom.Document
import org.w3c.dom.Element


class S3CacheProvider : CacheProvider<S3CacheConfiguration> {
    override fun getXmlSchemaLocation() = "jpms://net.woggioni.rbcs.server.s3/net/woggioni/rbcs/server/s3/schema/rbcs-s3.xsd"

    override fun getXmlType() = "s3CacheType"

    override fun getXmlNamespace() = "urn:net.woggioni.rbcs.server.s3"

    val xmlNamespacePrefix: String
        get() = "rbcs-s3"

    override fun deserialize(el: Element): S3CacheConfiguration {
        val bucket = el.renderAttribute("bucket") ?: throw ConfigurationException("bucket attribute is required")
        val accessKey = el.renderAttribute("access-key") ?: throw ConfigurationException("access-key attribute is required")
        val secretKey = el.renderAttribute("secret-key") ?: throw ConfigurationException("secret-key attribute is required")
        return S3CacheConfiguration(
            el.renderAttribute("endpoint")?.let(URI::create),
            bucket,
            el.renderAttribute("region") ?: "us-east-1",
            accessKey,
            secretKey,
            el.renderAttribute("max-age")?.let(Duration::parse) ?: Duration.ofDays(1),
            el.renderAttribute("key-prefix"),
            el.renderAttribute("digest"),
            el.renderAttribute("enable-compression")?.let(String::toBoolean) ?: true,
            el.renderAttribute("compression-level")?.let(Integer::decode) ?: -1,
            el.renderAttribute("max-connections")?.let(Integer::parseInt) ?: S3CacheConfiguration.DEFAULT_MAX_CONNECTIONS,
            el.renderAttribute("connection-timeout")?.let(Duration::parse)?.let(Duration::toMillis)?.let(Long::toInt)
                ?: S3CacheConfiguration.DEFAULT_CONNECTION_TIMEOUT_MILLIS,
        )
    }

    override fun serialize(doc: Document, cache: S3CacheConfiguration) = cache.run {
        val result = doc.createElement("cache")
        Xml.of(doc, result) {
            attr("xmlns:${xmlNamespacePrefix}", xmlNamespace, namespaceURI = "http://www.w3.org/2000/xmlns/")
            attr("xs:type", "${xmlNamespacePrefix}:$xmlType", RBCS.XML_SCHEMA_NAMESPACE_URI)
            attr("bucket", bucket)
            endpoint?.let {
                attr("endpoint", it.toString())
            }
            attr("region", region)
            attr("access-key", accessKey)
            attr("secret-key", secretKey)
            keyPrefix?.let {
                attr("key-prefix", it)
            }
            digestAlgorithm?.let {
                attr("digest", it)
            }
            attr("max-age", maxAge.toString())
            attr("enable-compression", compressionEnabled.toString())
            attr("compression-level", compressionLevel.toString())
            attr("max-connections", maxConnections.toString())
            attr("connection-timeout", Duration.ofMillis(connectionTimeoutMillis.toLong()).toString())
        }
        result
    }
}
