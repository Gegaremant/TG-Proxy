package org.flowseal.tgwsproxy.ui

import org.flowseal.tgwsproxy.proxy.CfDomains
import org.flowseal.tgwsproxy.proxy.RawWebSocket
import org.flowseal.tgwsproxy.proxy.TelegramDC
import org.flowseal.tgwsproxy.service.ProxyConfig
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/**
 * Availability probe for the proxy route itself, used on Start.
 *
 * The target is the Telegram channel https://t.me/YaProFun, but the app has no
 * way to open Telegram from here — so the real question is: can a client reach
 * Telegram through the exact proxy route that will be used? That route is a
 * WebSocket to Telegram DC 2 over either:
 *
 *  - the Cloudflare proxy/worker endpoints (normal mode, CF proxy/worker
 *    ENABLED), or
 *  - direct `kws2.web.telegram.org` when the user disabled the CF proxy.
 *
 * Every attempt is made in the same two transports the proxy itself uses:
 *  - secure = true  -> wss:// … :443 with TLS (the normal mode),
 *  - secure = false -> ws:// … :80 with no TLS (the "noSecure" mode).
 *
 * The old implementation probed a direct HTTPS GET of t.me/YaProFun from the
 * phone and then flipped `noSecure` whenever that probe failed. That was
 * inverted: a network that blocks the web front end but still works over the
 * CF proxy/worker with TLS would be reported as unusable and switched to
 * plaintext — exactly the bad mode being applied. Here the route itself is
 * probed, TLS first, and `noSecure` is only set when plaintext actually works.
 */
object ChannelChecker {

    /** DC used by the probe; DC2 is the one Telegram clients usually pick. */
    private const val TEST_DC = 2

    /** Read deadline for a single WebSocket upgrade attempt. */
    private const val PROBE_TIMEOUT_MS = 5000

    /**
     * Probe the route in one transport mode.
     *
     * @param secure true = TLS on 443 (normal), false = plaintext on 80
     * @return true if at least one endpoint of the configured route answers
     */
    suspend fun isAvailable(secure: Boolean, config: ProxyConfig): Boolean = withContext(Dispatchers.IO) {
        try {
            if (config.useCfProxy) {
                // Cloudflare proxy: kws{dc}.<domain>. Try the pinned CF proxy
                // first, then the known pool, then the worker endpoint (with
                // the dst/dc query parameters the worker requires).
                val attempts = mutableListOf<Pair<String, String>>()
                val custom = config.cfProxyDomain.trim()
                    .removePrefix("wss://").removePrefix("https://").trimEnd('/')
                if (custom.isNotEmpty()) {
                    val host = "kws$TEST_DC.$custom"
                    attempts.add(host to "/apiws")
                }
                CfDomains.orderedDomains(TEST_DC).take(3).forEach { base ->
                    attempts.add("kws$TEST_DC.$base" to "/apiws")
                }
                if (config.cfWorkerDomain.isNotBlank()) {
                    val worker = config.cfWorkerDomain.trim()
                        .removePrefix("wss://").removePrefix("https://").trimEnd('/')
                    val path = "/apiws?dst=149.154.167.51&dc=$TEST_DC&media=0"
                    attempts.add(worker to path)
                }
                if (attempts.isEmpty()) {
                    // CF enabled but no domain configured at all: treat as broken
                    // for this route instead of silently probing direct.
                    return@withContext false
                }
                for ((host, path) in attempts) {
                    if (probeHost(host, host, path, secure)) return@withContext true
                }
                false
            } else {
                // Direct mode: the proxy always connects with TLS to
                // kws{dc}.web.telegram.org (plain 80 is not a direct mode), so
                // only the secure probe applies here.
                val endpoints = TelegramDC.wsDomains(TEST_DC, null)
                for (host in endpoints) {
                    if (probeHost(host, host, "/apiws", true)) return@withContext true
                }
                false
            }
        } catch (_: Exception) {
            false
        }
    }

    /** Single WebSocket upgrade; 101 + kept-open socket means the route works. */
    private suspend fun probeHost(ip: String, domain: String, path: String, secure: Boolean): Boolean =
        try {
            val ws = RawWebSocket.connect(
                ip, domain,
                path = path,
                connectTimeoutMs = 2500,
                readTimeoutMs = PROBE_TIMEOUT_MS,
                secure = secure
            )
            // Upgrade succeeded and the endpoint kept the socket open: usable.
            ws.close()
            true
        } catch (_: Exception) {
            false
        }
}
