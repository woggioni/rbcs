import net.woggioni.rbcs.api.CacheProvider;

module net.woggioni.rbcs.server.s3 {
    requires java.xml;
    requires kotlin.stdlib;
    requires io.netty.buffer;
    requires io.netty.common;
    requires io.netty.transport;
    requires io.netty.codec.http;
    requires io.netty.handler;
    requires net.woggioni.rbcs.api;
    requires net.woggioni.rbcs.common;
    requires org.slf4j;

    provides CacheProvider with net.woggioni.rbcs.server.s3.S3CacheProvider;

    opens net.woggioni.rbcs.server.s3.schema;
}
