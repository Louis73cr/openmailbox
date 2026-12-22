package expo.modules.clientcert

import android.content.Context
import android.security.KeyChain
import com.facebook.react.modules.network.OkHttpClientProvider
import java.net.Socket
import java.security.KeyStore
import java.security.Principal
import java.security.PrivateKey
import java.security.cert.X509Certificate
import javax.net.ssl.SSLContext
import javax.net.ssl.SSLEngine
import javax.net.ssl.SSLSocket
import javax.net.ssl.TrustManagerFactory
import javax.net.ssl.X509ExtendedKeyManager
import javax.net.ssl.X509TrustManager

/**
 * The client certificate chosen in Android's KeyChain, offered to the Open Mailbox server only
 * (never to other hosts that ask for one). Every `fetch` (React Native's and expo/fetch) builds
 * its OkHttp client through [OkHttpClientProvider], so one factory covers them all.
 */
object ClientCert {
  private const val PREFS = "client-cert"
  private lateinit var app: Context
  private val tls: SSLContext by lazy {
    SSLContext.getInstance("TLS").apply { init(arrayOf(Keys), arrayOf(trust), null) }
  }
  private val trust: X509TrustManager by lazy {
    TrustManagerFactory.getInstance(TrustManagerFactory.getDefaultAlgorithm())
      .apply { init(null as KeyStore?) }
      .trustManagers.filterIsInstance<X509TrustManager>().first()
  }

  fun install(context: Context) {
    app = context.applicationContext
    OkHttpClientProvider.setOkHttpClientFactory {
      OkHttpClientProvider.createClientBuilder(app).sslSocketFactory(tls.socketFactory, trust).build()
    }
  }

  private fun prefs() = app.getSharedPreferences(PREFS, Context.MODE_PRIVATE)

  fun alias(): String? = prefs().getString("alias", null)

  fun host(): String? = prefs().getString("host", null)

  fun save(alias: String?, host: String?) {
    prefs().edit().putString("alias", alias).putString("host", host).apply()
    // Sessions resumed without a certificate would skip it: start over.
    tls.clientSessionContext.ids.toList().forEach { tls.clientSessionContext.getSession(it)?.invalidate() }
  }

  private fun aliasFor(peerHost: String?): String? = alias()?.takeIf { peerHost != null && peerHost.equals(host(), ignoreCase = true) }

  private object Keys : X509ExtendedKeyManager() {
    override fun chooseClientAlias(keyType: Array<out String>?, issuers: Array<out Principal>?, socket: Socket?): String? =
      aliasFor((socket as? SSLSocket)?.handshakeSession?.peerHost ?: socket?.inetAddress?.hostName)

    override fun chooseEngineClientAlias(keyType: Array<out String>?, issuers: Array<out Principal>?, engine: SSLEngine?): String? =
      aliasFor(engine?.peerHost)

    // Blocking KeyChain reads: OkHttp runs handshakes off the main thread.
    override fun getCertificateChain(alias: String?): Array<X509Certificate>? =
      alias?.let { runCatching { KeyChain.getCertificateChain(app, it) }.getOrNull() }

    override fun getPrivateKey(alias: String?): PrivateKey? = alias?.let { runCatching { KeyChain.getPrivateKey(app, it) }.getOrNull() }

    override fun getClientAliases(keyType: String?, issuers: Array<out Principal>?): Array<String>? = alias()?.let { arrayOf(it) }

    override fun getServerAliases(keyType: String?, issuers: Array<out Principal>?): Array<String>? = null

    override fun chooseServerAlias(keyType: String?, issuers: Array<out Principal>?, socket: Socket?): String? = null
  }
}
