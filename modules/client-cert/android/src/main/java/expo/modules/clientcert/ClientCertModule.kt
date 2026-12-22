package expo.modules.clientcert

import android.security.KeyChain
import expo.modules.kotlin.Promise
import expo.modules.kotlin.exception.CodedException
import expo.modules.kotlin.modules.Module
import expo.modules.kotlin.modules.ModuleDefinition

class ClientCertModule : Module() {
  override fun definition() = ModuleDefinition {
    Name("ClientCert")

    Function("current") { ClientCert.alias()?.let { mapOf("alias" to it, "host" to ClientCert.host()) } }

    // Android's own picker over the certificates installed in Settings → Security → credentials.
    AsyncFunction("choose") { host: String, promise: Promise ->
      val activity = appContext.currentActivity ?: return@AsyncFunction promise.reject(CodedException("No activity"))
      KeyChain.choosePrivateKeyAlias(activity, { alias ->
        if (alias != null) ClientCert.save(alias, host)
        promise.resolve(alias)
      }, null, null, host, -1, ClientCert.alias())
    }

    Function("clear") { ClientCert.save(null, null) }
  }
}
