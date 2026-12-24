@file:Suppress("unused", "FunctionName")

package org.flowseal.tgwsproxy.service

import com.sun.jna.Library
import com.sun.jna.Native
import com.sun.jna.Pointer

/**
 * Нативный движок tgwsproxy (Rust cdylib) — JNA-обёртка.
 *
 * Зеркально Python-обёртке ``proxy/native.py``: одни и те же экспорты,
 * одни и те же семантики вызовов. Нативная библиотека собирается из
 * ``rust/src/`` (crate ``tgwsproxy``) и экспортирует обычные
 * C-символы без JNI-манглинга, поэтому JNA, а не ``external fun``.
 */
interface NativeProxy : Library {

    /** Запуск прокси: возвращает 0 при успехе, -1 если уже запущен, -3 при ошибке bind. */
    fun StartProxy(host: String, port: Int, dcIps: String, secret: String, verbose: Int): Int

    /** Остановка прокси: возвращает 0 при успехе, -1 если не запущен. */
    fun StopProxy(): Int

    /** Уведомление о смене сети (переподключение пула WS). */
    fun NotifyNetworkChanged()

    fun SetLogVerbose(verbose: Int)

    fun SetPoolSize(size: Int)

    fun SetBufferSizeKb(kb: Int)

    fun SetSecret(secret: String)

    fun SetCfProxyConfig(enabled: Int, priority: Int, userDomain: String)

    fun SetCfWorkerDomains(domains: String)

    fun SetCfProxyCacheDir(cacheDir: String)

    fun SetFakeTlsDomain(domain: String)

    fun SetDisableSecure(v: Int)

    fun SetForceTestDc(v: Int)

    fun SetProxyProtocol(v: Int)

    fun SetH2Enabled(v: Int)

    fun GetSecretWithPrefix(): String?

    fun GetStats(): String?

    fun FreeString(p: Pointer?)

    companion object {
        /**
         * Загружает libtgwsproxy.so из jniLibs (ABI выбирает Android сам).
         * Вызывать до любого обращения к функциям интерфейса.
         */
        val instance: NativeProxy by lazy {
            Native.load("tgwsproxy", NativeProxy::class.java) as NativeProxy
        }
    }
}
