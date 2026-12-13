package net.woggioni.rbcs.server.s3.client

import io.netty.handler.codec.http.HttpObject

interface S3ResponseHandler {

    /** Receives the head of the response followed by its content, `HttpContent` messages have to be released */
    fun responseReceived(response: HttpObject)

    fun exceptionCaught(ex: Throwable)
}
