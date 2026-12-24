package org.flowseal.tgwsproxy.service

import android.content.Context
import androidx.datastore.core.DataStore
import androidx.datastore.preferences.core.Preferences
import androidx.datastore.preferences.core.booleanPreferencesKey
import androidx.datastore.preferences.core.edit
import androidx.datastore.preferences.core.intPreferencesKey
import androidx.datastore.preferences.core.stringPreferencesKey
import androidx.datastore.preferences.preferencesDataStore
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext

/**
 * Хранилище конфигурации на Jetpack DataStore (миграция из arch1).
 *
 * Публичный синхронный API сохранён без изменений, чтобы Kotlin UI и
 * ProxyService работали без переписывания. При первом создании данные
 * переносятся из старого SharedPreferences("proxy_config").
 */
class ProxyConfig(context: Context) {

    private val appContext = context.applicationContext
    private val dataStore: DataStore<Preferences> = appContext.proxyDataStore

    private object Keys {
        val HOST = stringPreferencesKey("host")
        val PORT = intPreferencesKey("port")
        val DC_IPS = stringPreferencesKey("dc_ips")
        val POOL_SIZE = intPreferencesKey("pool_size")
        val BUF_KB = intPreferencesKey("buf_kb")
        val AUTOSTART = booleanPreferencesKey("autostart")
        val AUTO_CHECK = booleanPreferencesKey("auto_check")
        val AUTO_CONNECT = booleanPreferencesKey("auto_connect")
        val SECRET = stringPreferencesKey("secret")
        val FAKE_TLS_DOMAIN = stringPreferencesKey("fake_tls_domain")
        val THEME_MODE = stringPreferencesKey("theme_mode")
        val LANGUAGE = stringPreferencesKey("language")
        val SHOW_LOGS = booleanPreferencesKey("show_logs")
        val FIRST_LAUNCH = booleanPreferencesKey("first_launch")
        val USE_CF_PROXY = booleanPreferencesKey("use_cf_proxy")
        val NO_SECURE = booleanPreferencesKey("no_secure")
        val CF_PROXY_DOMAIN = stringPreferencesKey("cf_proxy_domain")
        val CF_WORKER_DOMAIN = stringPreferencesKey("cf_worker_domain")
        val UPSTREAM_PROXY = stringPreferencesKey("upstream_proxy")
        val DNS_SERVERS = stringPreferencesKey("dns_servers")
        val MIGRATED = booleanPreferencesKey("migrated_from_shared_prefs")
    }

    init {
        migrateFromSharedPreferences()
    }

    /** Одноразовый перенос настроек из SharedPreferences в DataStore. */
    private fun migrateFromSharedPreferences() {
        val legacy = appContext.getSharedPreferences("proxy_config", Context.MODE_PRIVATE)
        runBlocking(Dispatchers.IO) {
            withContext(Dispatchers.IO) {
                dataStore.edit { prefs ->
                    if (prefs[Keys.MIGRATED] == true) return@edit
                    for ((name, value) in legacy.all) {
                        val key = stringPreferencesKey(name)
                        when (value) {
                            is String -> prefs[key] = value
                            is Int -> prefs[intPreferencesKey(name)] = value
                            is Boolean -> prefs[booleanPreferencesKey(name)] = value
                            is Long -> prefs[androidx.datastore.preferences.core.longPreferencesKey(name)] = value
                        }
                    }
                    prefs[Keys.MIGRATED] = true
                }
            }
            if (legacy.all.isNotEmpty()) legacy.edit().clear().apply()
        }
    }

    private fun <T> read(key: Preferences.Key<T>, fallback: () -> T): T = runBlocking(Dispatchers.IO) {
        withContext(Dispatchers.IO) {
            dataStore.data.first()[key] ?: fallback()
        }
    }

    private fun <T> write(key: Preferences.Key<T>, value: T) {
        runBlocking(Dispatchers.IO) {
            withContext(Dispatchers.IO) {
                dataStore.edit { it[key] = value }
            }
        }
    }

    var host: String
        get() = read(Keys.HOST) { "0.0.0.0" }
        set(value) = write(Keys.HOST, value)

    var port: Int
        get() = read(Keys.PORT) {
            val p = (10000..60000).random()
            write(Keys.PORT, p)
            p
        }
        set(value) = write(Keys.PORT, value)

    var dcIps: List<String>
        get() = read(Keys.DC_IPS) { "2:149.154.167.220,4:149.154.167.220" }
            .split(",").filter { it.isNotBlank() }
        set(value) = write(Keys.DC_IPS, value.joinToString(","))

    var poolSize: Int
        get() = read(Keys.POOL_SIZE) { 4 }
        set(value) = write(Keys.POOL_SIZE, value)

    var bufKb: Int
        get() = read(Keys.BUF_KB) { 256 }
        set(value) = write(Keys.BUF_KB, value)

    var autostart: Boolean
        get() = read(Keys.AUTOSTART) { false }
        set(value) = write(Keys.AUTOSTART, value)

    /**
     * Auto connection check on Start: probe SNI domains and pick the fastest
     * fake-TLS domain before launching the proxy. Default on (current behaviour).
     */
    var autoCheck: Boolean
        get() = read(Keys.AUTO_CHECK) { true }
        set(value) = write(Keys.AUTO_CHECK, value)

    /**
     * Auto-connect: start the proxy automatically when the app is opened.
     * Off by default — the user is asked on the very first launch.
     */
    var autoConnect: Boolean
        get() = read(Keys.AUTO_CONNECT) { false }
        set(value) = write(Keys.AUTO_CONNECT, value)

    var secret: String
        get() = read(Keys.SECRET) {
            // Generate a random 32-hex-char secret
            List(32) { (0..15).random().toString(16) }.joinToString("").also {
                write(Keys.SECRET, it)
            }
        }
        set(value) = write(Keys.SECRET, value)

    var fakeTlsDomain: String
        get() = read(Keys.FAKE_TLS_DOMAIN) { "sberbank.ru" }
        set(value) = write(Keys.FAKE_TLS_DOMAIN, value)

    /** Theme mode: "system", "light", or "dark". Dark is the default. */
    var themeMode: String
        get() = read(Keys.THEME_MODE) { "dark" }
        set(value) = write(Keys.THEME_MODE, value)

    var language: String
        get() = read(Keys.LANGUAGE) { "auto" }
        set(value) = write(Keys.LANGUAGE, value)

    var showLogs: Boolean
        get() = read(Keys.SHOW_LOGS) { false }
        set(value) = write(Keys.SHOW_LOGS, value)

    var isFirstLaunch: Boolean
        get() = read(Keys.FIRST_LAUNCH) { true }
        set(value) = write(Keys.FIRST_LAUNCH, value)

    var useCfProxy: Boolean
        get() = read(Keys.USE_CF_PROXY) { true }
        set(value) = write(Keys.USE_CF_PROXY, value)

    /**
     * Disable TLS for Cloudflare proxy / worker connections (port 80 instead
     * of 443). Mirrors the desktop "no_secure" option: some networks throttle
     * or block the TLS handshake, which shows up as repeated read timeouts.
     */
    var noSecure: Boolean
        get() = read(Keys.NO_SECURE) { false }
        set(value) = write(Keys.NO_SECURE, value)

    var cfProxyDomain: String
        // Sanitize on read: users sometimes paste "proxy://domain", "wss://domain/path"
        // etc. — anything scheme/path-like must not leak into "kws{dc}.{domain}".
        get() = read(Keys.CF_PROXY_DOMAIN) { "" }
            .trim()
            .replace(Regex("[a-zA-Z][a-zA-Z0-9+.\\-]*://"), "")
            .substringBefore('/')
            .trim()
        set(value) = write(Keys.CF_PROXY_DOMAIN, value.trim())

    /**
     * Cloudflare Worker domain (e.g. "mwapp-is-super.workers.dev"). When set,
     * the proxy relays via  wss://{domain}/apiws?dst={dc_ip}&dc={dc}  following
     * the desktop (Python) cf_worker fallback. Empty = disabled.
     */
    var cfWorkerDomain: String
        get() = read(Keys.CF_WORKER_DOMAIN) { "" }
        set(value) = write(Keys.CF_WORKER_DOMAIN, value)

    /**
     * Upstream SOCKS5 proxy for all outbound connections, e.g. Hiddify's
     * local port ("127.0.0.1:2334"). Empty = connect directly.
     */
    var upstreamProxy: String
        get() = read(Keys.UPSTREAM_PROXY) { "" }
        set(value) = write(Keys.UPSTREAM_PROXY, value)

    /**
     * DNS servers (comma/newline separated) used for manual DNS resolution of
     * CF proxy domains when the system DNS cannot resolve them. Empty = use
     * the built-in default list (public + known ISP resolvers).
     */
    var dnsServers: String
        get() = read(Keys.DNS_SERVERS) { "" }
        set(value) = write(Keys.DNS_SERVERS, value)

    fun parseDnsServers(): List<String> {
        val raw = dnsServers
        return raw.split(',', ';', ' ', '\n')
            .map { it.trim() }
            .filter { it.isNotEmpty() }
    }

    fun parseDcOpt(): Map<Int, String> {
        val result = mutableMapOf<Int, String>()
        for (entry in dcIps) {
            val parts = entry.split(":", limit = 2)
            if (parts.size == 2) {
                val dc = parts[0].trim().toIntOrNull() ?: continue
                val ip = parts[1].trim()
                if (ip.isNotEmpty()) result[dc] = ip
            }
        }
        return result
    }
}

private val Context.proxyDataStore: DataStore<Preferences> by preferencesDataStore(name = "proxy_config")
