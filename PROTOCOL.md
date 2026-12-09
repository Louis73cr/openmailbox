# Protocole Open Mailbox (`openmailbox`, version `1`)

Contrat HTTP entre un client Open Mailbox (web, desktop, mobile) et un serveur compatible
(implémentation de référence : `core/crates/mail-web`). Ce document suffit pour écrire un client
ou un serveur tiers ; en cas de doute, le code fait foi :

| Sujet | Source |
|---|---|
| Routes, auth, RPC | `core/crates/mail-web/src/lib.rs` (`router()`, `App::caller`, `App::user`, `dispatch`) |
| Sessions, OIDC | `core/crates/mail-web/src/auth.rs` |
| `/api/sync/*` | `core/crates/mail-web/src/sync.rs` |
| Types (records, enums) | `core/crates/mail-ffi/src/lib.rs`, `core/crates/mail-ffi/src/device_sync.rs` |
| Bindings TS de référence | `modules/mail-core/src/generated/mail_ffi.ts`, client web `modules/mail-core/src/index.web.ts` |
| Format des blocs | `core/crates/mail-crypto/src/chain.rs`, `core/crates/mail-crypto/src/sync.rs` |

## 1. Versionnement — stable v1

- Identifiant : `"protocol": "openmailbox"`, `"version": "1"`.
- Restent en v1 les ajouts : nouvelles méthodes RPC, nouveaux champs **optionnels**, nouveaux
  événements, nouvelles capacités, nouvelles valeurs d'`auth`.
- Passent en v2 : suppression ou renommage d'une route, d'une méthode, d'un champ ; champ
  optionnel devenu obligatoire ; changement de sens d'un champ ou d'un code de statut.
- Les clients **doivent ignorer** champs, événements (`tag` inconnu), capacités et modes d'auth
  inconnus. Un serveur doit tolérer l'absence des champs optionnels (`Option<T>`).
- Chaque section porte « stable v1 » (couvert par la règle ci-dessus) ou « expérimental »
  (peut changer sans changement de version ; à n'utiliser que si la capacité est annoncée).

## 2. Format des données — stable v1

Le JSON suit les conventions des bindings TypeScript uniffi (test
`wire_format_matches_uniffi_typescript` dans `mail-web/src/lib.rs`) :

| Rust | JSON |
|---|---|
| Record (`struct`) | objet, champs en camelCase (`account_id` → `accountId`) |
| Enum à données | `{"tag": "Variante", "inner": {champs camelCase}}` ; variante sans données : `{"tag": "Variante"}` |
| Enum C (`Security`, `MailboxRole`, `Category`, `Keyword`, `SyncErrorKind`) | **entier** = index de la variante (ex. `Keyword.Flagged` = `1`) |
| `Option<T>` | `null` ou absent en entrée ; `null` en sortie |
| Identifiants (comptes, boîtes, fils, mails) | chaînes (entiers décimaux pour boîtes/fils/mails) |
| `u32`, `u64`, `f64` | nombre JSON |

Exemple : `{"tag":"SyncState","inner":{"accountId":"1","status":{"tag":"Failed","inner":{"kind":1,"message":"x"}}}}`.

## 3. Découverte — stable v1

### `GET /.well-known/openmailbox`

Sans authentification, en-tête `Access-Control-Allow-Origin: *`. Derrière un sous-chemin (ingress
Home Assistant, reverse proxy) : `<base>/.well-known/openmailbox`, et toutes les routes ci-dessous
sont relatives à `<base>`.

```json
{
  "protocol": "openmailbox",
  "version": "1",
  "name": "mail.example.org",
  "server_version": "0.4.0",
  "capabilities": ["rpc", "events", "attachments", "upload", "image", "sync"],
  "auth": ["password", "oidc"],
  "oidc": {"issuer": "https://auth.example.org/application/o/mail/", "client_id": "openmailbox"}
}
```

| Champ | Sens |
|---|---|
| `name` | variable `SERVER_NAME`, sinon `Open Mailbox` (jamais le nom d'hôte de la machine) |
| `server_version` | version du crate serveur (informative, ne pas l'utiliser pour la compatibilité) |
| `capabilities` | sections disponibles : `rpc` (§5), `events` (§6), `attachments`, `upload`, `image` (§7), `sync` (§8) |
| `auth` | sous-ensemble de `password` (seulement si la connexion par mot de passe est active : `LOGIN_PASSWORD`, par défaut s'il existe des utilisateurs serveur), `oidc` (bearer JWT), `oidc-web` (connexion navigateur, absente si `LOGIN_OIDC=off`), `proxy` (en-tête de reverse proxy), `none` (mono-utilisateur) |
| `oidc` | présent seulement si un fournisseur OIDC est configuré ; `name` = libellé du bouton (« Se connecter avec `<name>` » : `OIDC_NAME`, sinon l'hôte de l'issuer) |

### `GET /api/auth-config`

Sans authentification. `{"password": bool, "passkey": bool, "oidc": {"issuer", "clientId", "name"} | null, "webLogin": bool, "autoRedirect": bool}`
(`password`, `passkey`, `webLogin` = méthodes proposées par la page `/login` selon `LOGIN_*` ;
`autoRedirect` = `OIDC_AUTO_REDIRECT`). Préférer `/.well-known/openmailbox` ; cette route reste pour les
clients existants.

## 4. Authentification — stable v1 (`oidc-web` : expérimental)

Ordre d'évaluation (`App::caller`) : jeton de session (bearer puis cookie) → jeton d'accès OIDC
(bearer) → en-tête de proxy si `USER_HEADER` est configuré (jamais d'utilisateur unique alors : sans
l'en-tête, `401`), sinon utilisateur unique → `401`. Les sessions ouvertes par OIDC navigateur
n'ont pas de mot de passe : leur coffre est ouvert par la clé du serveur, comme le bearer OIDC.

**Espaces de noms.** Chaque source d'identité a ses propres dossiers `<DATA_DIR>/<dossier>/` : un
même nom venu de deux sources désigne deux personnes différentes.

| Source | Dossier |
|---|---|
| Utilisateur à mot de passe, mono-utilisateur | `<nom>` (ne peut pas commencer par `oidc-` ni `proxy-`) |
| OIDC (bearer ou navigateur) | `oidc-<8 premiers hex de SHA-256(issuer)>-<sub>` ; un `sub` de plus de 64 caractères ou hors `[A-Za-z0-9._@-]` est haché : `oidc-<issuer>.<32 hex de SHA-256(sub)>`. Jamais `preferred_username`, modifiable côté fournisseur |
| En-tête de proxy | `proxy-<nom>` (un ancien dossier `<nom>` d'un utilisateur proxy est renommé au premier accès, sauf s'il appartient à un utilisateur à mot de passe) |

`SINGLE_USER` est refusé au démarrage avec OIDC, `PUBLIC_URL` ou des utilisateurs à mot de passe :
toute requête non authentifiée deviendrait cet utilisateur.

**Limites (sans authentification).** Corps ≤ 64 KiB sur les routes de connexion (`/api/login`,
`/api/login/passkeys`, `/api/passkeys*`, `/api/oidc/*`, `/api/logout`, découverte) → `413`. Échecs de
connexion par adresse cliente (IPv6 par /64) : 10, puis un de plus toutes les 30 s ; au-delà `429`
avec `Retry-After: 30`, avant toute vérification du mot de passe. Argon2id : 2 vérifications à la
fois, `503 busy, retry` après 10 s d'attente. L'adresse cliente est le pair TCP, ou, depuis un
`TRUSTED_PROXIES`, la dernière adresse de `X-Forwarded-For` qui n'est pas un proxy de confiance.
Chaque échec est journalisé sur stderr :
`mail-web: authentication failure user="<nom>" ip=<adresse>` (à faire lire par CrowdSec/fail2ban).

| Mode | Requête | Effet |
|---|---|---|
| Mot de passe | `POST /api/login` `{"username","password"}` | `200 {"token": "<64 hex>"}` + `Set-Cookie: __Host-omw_session=<token>; Path=/; Max-Age=2592000; HttpOnly; Secure; SameSite=Strict`. Échec : `401 bad credentials` (après ~1 s) ; trop d'échecs : `429`. Ouvre aussi le coffre des secrets de l'utilisateur (Argon2id, lent). |
| Passkey (expérimental) | `POST /api/login` `{"username","credentialId","prf"}` (base64url) | Comme le mot de passe (même session, même `401 bad credentials` après ~1 s). `prf` = sortie WebAuthn PRF (32 o) de la passkey sur son sel : elle doit ouvrir un emplacement passkey du coffre de l'utilisateur, c'est la preuve. Utilisateurs à mot de passe uniquement ; la session est liée au mot de passe courant. Voir « Passkeys » ci-dessous. |
| Session | `Authorization: Bearer <token>` ou cookie `__Host-omw_session` (l'ancien nom `omw_session` est encore lu) | Durée **absolue**, jamais prolongée : 30 jours (mot de passe), 7 jours (OIDC navigateur : au-delà, le fournisseur est redemandé et peut refuser). Révoquée par changement de mot de passe ou `mail-web session revoke <dossier>\|--all` (pris en compte à la requête suivante). |
| Bearer OIDC | `Authorization: Bearer <access token JWT>` | Signature via le JWKS de l'émetteur (`<issuer>/.well-known/openid-configuration` → `jwks_uri`, clés RSA/EC uniquement ; un `kid` inconnu relit le JWKS au plus une fois par minute), `iss` = issuer exact, `aud` contient `client_id`, `exp` et `sub` requis. Utilisateur = dossier `oidc-…` de `iss` + `sub` (voir ci-dessus). |
| OIDC navigateur | `GET /api/oidc/login` | `303` vers l'IdP (code + PKCE S256, `state`, `nonce` ; cookie `__Host-omw_oidc`). 20 connexions en cours au plus par adresse (`429`). `GET /api/oidc/callback` pose le cookie `__Host-omw_session` (7 jours) puis redirige vers l'app ; échec ou annulation : `303` vers `<base>/login?error=oidc` (la page affiche l'erreur et ne redirige jamais d'elle-même vers l'IdP). `404` si `LOGIN_OIDC=off`. |
| Déconnexion | `POST /api/logout` (bearer ou cookie) | Supprime la session, efface les cookies (`__Host-omw_session` et `omw_session`), répond `null`. À la dernière session de l'utilisateur, le coffre est reverrouillé. |
| Proxy | en-tête `USER_HEADER` (ex. `X-authentik-username`) | Accepté seulement depuis les adresses `TRUSTED_PROXIES`. |
| Mono-utilisateur | aucun | `SINGLE_USER` : toute requête sans autre identité est cet utilisateur. |

Méthodes coupées par l'administrateur (`LOGIN_PASSWORD=off`, `LOGIN_PASSKEY=off`) : `403 sign-in
method turned off` sur `POST /api/login` (mot de passe ou passkey) et les routes passkey.

Noms d'utilisateur valides : lettres, chiffres, `._-@`, 128 caractères au plus, ne commençant pas par `.`,
ni `vault.key`, `vault.key.*`, `options.json` (fichiers du serveur à côté des dossiers) ; sinon `400 bad user name`.

Codes : `401` = non connecté (corps texte : `no user`, `unknown session`, erreur JWT…).
`401 sign in again` = utilisateur à mot de passe dont le coffre est verrouillé (redémarrage du
serveur) : refaire `POST /api/login`. Les utilisateurs OIDC/proxy/mono-utilisateur ont un coffre
déverrouillé par la clé du serveur, sans action du client.

Le mode desktop local (`/desktop-login?token=`, cookie `omw_token`) est interne à l'app desktop,
hors protocole.

### Passkeys — expérimental

Optionnel, en plus du mot de passe (jamais à sa place). Le *relying party* est l'hôte de la page ;
le serveur ne vérifie aucune signature WebAuthn : la sortie PRF ouvre l'emplacement ou échoue
(AEAD). Elle n'est ni journalisée ni conservée.

| Requête | Auth | Réponse |
|---|---|---|
| `POST /api/login/passkeys` `{"username"}` | aucune | `200 {"credentials": [{"id","salt"}]}` (base64url) pour `allowCredentials` et `prf.evalByCredential` (`first` = `salt`). Nom inconnu ou sans passkey : un leurre, toujours le même pour ce nom. |
| `GET /api/passkeys` | session mot de passe | `200 {"user","passkeys": [{"id","name"}]}` ; `403` pour OIDC/proxy/mono-utilisateur. |
| `POST /api/passkeys` `{"password","credentialId","salt","prf","name"}` | session mot de passe + mot de passe redemandé | `200 null`. Sans `credentialId` : vérifie seulement le mot de passe (avant de solliciter l'authentificateur). Mauvais mot de passe : `401` après ~1 s ; passkey déjà présente : `500`. |
| `POST /api/passkeys/delete` `{"credentialId"}` | session mot de passe | `200 null` |

## 5. RPC — stable v1 (méthodes `sync*` : expérimental)

`POST /api/rpc/{method}`, `Content-Type: application/json`, corps = **tableau JSON des arguments
positionnels** (dans l'ordre du tableau ci-dessous ; argument manquant = `null`). Réponse `200` :
la valeur JSON de retour (`null` pour `()`).

| Statut | Cas | Corps |
|---|---|---|
| 200 | succès | valeur JSON |
| 400 | argument mal typé, JSON invalide | texte |
| 401 | non authentifié / `sign in again` | texte |
| 403 | `send` : pièce jointe hors du dossier d'upload | texte |
| 404 | méthode inconnue ; `unlockAccount` avec `STORED_SECRET` sans secret stocké | texte |
| 413 | corps > 50 MiB (64 KiB sur les routes de connexion, §4) | texte |
| 415 | `Content-Type` JSON absent | texte |
| 422 | erreur métier : **`CoreError` en JSON** (ou, si le corps n'est pas un tableau JSON, texte : distinguer par `Content-Type`) | `CoreError` |
| 423 | coffre des secrets verrouillé | texte |
| 500 | erreur interne | texte |

`CoreError` (`mail-ffi/src/lib.rs`) : `Network{message}`, `Auth`, `Server{message}`, `Storage{message}`,
`NotFound`, `InvalidInput{message}`.

### Méthodes

Types : `core/crates/mail-ffi/src/lib.rs` sauf mention `device_sync.rs`.

| Méthode | Arguments | Retour |
|---|---|---|
| `discover` | `email: string` | `ServerConfig` |
| `addAccount` | `config: AccountConfig`, `secret: string`, `pop3: Pop3Options \| null` (`{leaveOnServer: bool}` : compte POP3 relevé sur le serveur `imap` ; `null`/absent = IMAP) | `Account` (le secret est gardé dans le coffre) |
| `unlockAccount` | `accountId: string`, `secret: string` | `null` |
| `updatePassword` | `accountId`, `secret: string` | `null` |
| `removeAccount` | `accountId` | `null` |
| `hasSecret` | `accountId` | `bool` (secret présent dans le coffre) |
| `listAccounts` | — | `Account[]` (`Account.pop3` : `Pop3Options` ou `null`) |
| `renameAccount` | `accountId`, `displayName: string` | `null` |
| `listMailboxes` | `accountId: string \| null` | `Mailbox[]` |
| `listThreads` | `scope: ThreadScope`, `filter: ThreadFilter`, `category: Category \| null`, `cursor: string \| null`, `limit: u32` | `ThreadPage` |
| `threadEmails` | `threadId`, `contextMailboxId: string \| null` | `EmailSummary[]` |
| `checkNewMail` | `budgetMs: u32` | `NewMessage[]` |
| `body` | `emailId` | `RenderedBody` |
| `unsubscribe` | `emailId` | `UnsubscribeOutcome` (`Done` \| `OpenInBrowser{url}`) |
| `suggestAddresses` | `query: string`, `limit: u32` | `Address[]` |
| `search` | `query: string`, `limit: u32`, `mailboxIds: string[]` | `SearchHit[]` |
| `setSenderCategory` | `sender: string`, `category: Category` | `null` |
| `setKeywords` | `emailIds: string[]`, `add: Keyword[]`, `remove: Keyword[]` | `null` |
| `setThreadKeywords` | `mailboxId`, `threadId`, `add: Keyword[]`, `remove: Keyword[]` | `null` |
| `moveThread` | `mailboxId`, `threadId`, `destination: Destination`, `holdMs: u32` | `Relocation` |
| `moveEmails` | `emailIds: string[]`, `fromMailboxId`, `destination: Destination`, `holdMs: u32` | `Relocation` |
| `send` | `draft: Draft` | `null` |
| `syncNow` | `accountId: string \| null` | `null` (asynchrone, suivre les événements) |
| `openMailbox` | `mailboxId` | `null` |
| `loadOlder` | `mailboxId` | `null` |
| `onForeground` | — | `null` |
| `syncStatus` | — | `ChainStatus` (`device_sync.rs`) + `serverDevice: true` et `serverDeviceNotice: string` (texte à afficher : ce serveur lit les données synchronisées, voir §8) |
| `syncDevices` | — | `SyncDeviceInfo[]` |
| `syncRecords` | — | `SyncRecord[]` |
| `syncCreate` | — | `string` (24 mots de récupération) |
| `syncRestore` | `words: string` | `ChainStatus` |
| `syncOfferQr` | — | `string` (contenu du QR) |
| `syncAddDevice` | `qr: string` | `string` (empreinte de l'appareil ajouté) |
| `syncPull` | — | `ChainStatus` (tire, puis publie les comptes du serveur : voir §8) |
| `syncPublishAccounts` | — | `ChainStatus` (même chose que `syncPull`, nom explicite) |
| `syncPush` | `records: SyncRecord[]` | `ChainStatus` |
| `syncRevoke` | `fingerprint: string` | `ChainStatus` |

Enums utiles : `ThreadScope` = `Unified` \| `Mailbox{mailboxId}` ; `Destination` = `Mailbox{mailboxId}` \|
`Inbox` \| `Archive` \| `Junk` \| `Trash` ; `Keyword` = 0 Seen, 1 Flagged, 2 Answered ;
`Category` = 0 Primary, 1 Transactions, 2 Updates, 3 Promotions ; `MailboxRole` = 0 Inbox, 1 Sent,
2 Drafts, 3 Trash, 4 Junk, 5 Archive, 6 All, 7 Flagged ; `Security` = 0 Tls, 1 StartTls.
Les méthodes `sync*` font de ce serveur un appareil de la chaîne de l'utilisateur, stockée sur ce
même serveur (§8) : lue et écrite en interne, sans requête sortante (aucune URL fournie par le client).
Les méthodes qui changent un compte (`addAccount`, `updatePassword`, `removeAccount`,
`renameAccount`) le publient aussi dans la chaîne si l'appareil du serveur en est membre (§8).

### Secret stocké

Le serveur garde le mot de passe de chaque compte mail dans le coffre de l'utilisateur
(`addAccount`, `updatePassword`). Pour réouvrir un compte sans renvoyer le mot de passe, le client
appelle `unlockAccount(accountId, "\u0000stored")` (`STORED_SECRET` : un octet NUL suivi de `stored`).
`404 no stored secret` si rien n'est stocké (vérifiable avant avec `hasSecret`) ; le client
demande alors le mot de passe à l'utilisateur.

### Pièces jointes sortantes

`Draft.attachments[].path` doit être un chemin renvoyé par `POST /api/upload` (§7), sinon
`403`. Les fichiers uploadés sont supprimés après l'envoi, qu'il réussisse ou non.

## 6. Événements — stable v1

`GET /api/events` : flux Server-Sent Events (`text/event-stream`), mêmes règles d'auth que le RPC.
Chaque message a une ligne `data:` contenant un `CoreEvent` JSON (format tag/inner). Des
commentaires de keep-alive (`:`) sont envoyés périodiquement ; les ignorer. Pas d'`id:` ni de
reprise : après reconnexion, ou si le client est lent (tampon de 256 événements, les plus anciens
sont perdus), recharger l'état par RPC.

| `tag` | `inner` |
|---|---|
| `MailboxesChanged` | `{mailboxIds: string[]}` |
| `AccountsChanged` | — |
| `SyncState` | `{accountId, status: SyncStatus}` ; `SyncStatus` = `Idle{lastSyncedAt: number \| null}` \| `Syncing` \| `Failed{kind: SyncErrorKind (0 Network, 1 Auth, 2 Server), message}` \| `Offline` |
| `AuthRequired` | `{accountId}` (le mot de passe du compte mail est refusé) |
| `OpFailed` | `{accountId, message}` |

## 7. Fichiers — stable v1

| Route | Requête | Réponse |
|---|---|---|
| `GET /api/attachment/{emailId}/{index}` | `index` : position (u32) dans `RenderedBody.attachments` | `200` ; png, jpeg, gif, webp, pdf : leur type et `Content-Disposition: inline; filename*=UTF-8''…` ; tout le reste : `application/octet-stream` et `attachment; filename*=UTF-8''…`. CSP `sandbox` sauf PDF. Erreur métier : `422 CoreError` |
| `POST /api/upload?name=<fichier>` | corps brut (≤ 50 MiB), `Content-Type: application/octet-stream` conseillé ; `/`, `\`, NUL retirés du nom, défaut `file` | `200 {"path": "<chemin serveur>"}` à mettre dans `OutgoingAttachment.path` ; `413 upload quota reached` au-delà de 200 MiB en attente par utilisateur (les fichiers jamais envoyés sont supprimés après 24 h) |
| `GET /api/image?url=<url>` | proxy d'images (avatars, images de mails) | `200` avec le `Content-Type` d'origine, `Cache-Control: private, max-age=604800`, `X-Content-Type-Options: nosniff`, CSP `sandbox` ; `400 bad url` ; `404 no image` |

Contraintes de `/api/image` : `https` uniquement (y compris à chaque redirection, 4 sauts max),
hôte résolu vers des IP publiques seulement (pas de privé, loopback, lien-local, CGNAT, ULA,
multicast, réservé 240/4, 0/8, 192.0.0/24, banc de test 198.18/15, documentation ; IPv4 dans IPv6 :
mappée, compatible, NAT64 `64:ff9b::/96`, 6to4 `2002::/16` jugées sur l'IPv4), connexion aux
adresses vérifiées elles-mêmes (pas de seconde résolution DNS), réponse `image/*`, non vide,
≤ 10 MiB, délai 10 s.

Corps bruts (`/api/upload`, `/api/sync/*`) : `415` pour `text/plain`,
`application/x-www-form-urlencoded`, `multipart/form-data` (types qu'un formulaire ou un `fetch`
d'un autre site envoie sans pré-vérification CORS) et pour toute requête marquée
`Sec-Fetch-Site: cross-site|same-site`. Sans `Content-Type` (clients natifs) : accepté.

Toutes les réponses portent `X-Content-Type-Options: nosniff`. Les pages HTML de l'app portent
`Content-Security-Policy: default-src 'self'; script-src 'self' 'nonce-<aléatoire>' 'unsafe-eval'; …;
object-src 'none'; base-uri 'none'; frame-ancestors 'self' <FRAME_ANCESTORS>` ; le seul script en
ligne (`window.__OMW_BASE__`) porte le nonce.

## 8. Synchronisation entre appareils (`/api/sync/*`) — expérimental

Stockage « zero-knowledge » de la chaîne de synchronisation d'un utilisateur : le serveur vérifie
chaque bloc ajouté sans aucun secret (continuité `seq` et hash précédent, tailles, signatures
hybrides, époques et règles de membres, `Chain::verify_next`) mais ne lit jamais le contenu chiffré ;
les clients revérifient tout. Ces routes n'exigent pas le coffre déverrouillé (pas de
`423`) ; auth comme §4.

**Le serveur comme appareil (optionnel).** Le stockage reste aveugle, mais l'utilisateur peut
inscrire l'appareil du serveur (`syncCreate`, `syncRestore`, ou un autre appareil scanne le QR de
`syncOfferQr`). À partir de là **le serveur lit tout le contenu synchronisé** (comptes, mots de
passe des boîtes, réglages) et y **publie** les comptes qu'il connaît, mots de passe compris :
`account/<email>` `config` (exactement les octets du mobile, `src/core/deviceSync.ts`),
`account/<email>` `password` et `identity/<email>` `name`. Publication à `syncPull` /
`syncPublishAccounts`, `syncCreate`, `syncRestore` et après chaque changement de compte fait sur le
serveur ; un champ n'est poussé que si la valeur du serveur a changé depuis sa dernière publication
(empreintes à clé dans `<dossier>/sync-published.json`, jamais les valeurs) : une valeur écrite
depuis par un autre appareil n'est pas écrasée, un compte supprimé ailleurs n'est pas recréé ; un
compte supprimé sur le serveur est supprimé de la chaîne. Pas d'inscription, pas de lecture ni de
publication. `syncStatus` renvoie `serverDevice: true` et `serverDeviceNotice` pour l'afficher.
Révoquer l'appareil du serveur (`syncRevoke` depuis un autre appareil) l'empêche de lire la suite.

| Route | Requête | Réponse |
|---|---|---|
| `GET /api/sync/blocks?since=N` | `N` entier ≥ 0, défaut 0 | `200 application/octet-stream` : blocs `N..` en trames |
| `POST /api/sync/blocks` | corps = une ou plusieurs trames | `200` JSON : nouvelle longueur de la chaîne (prochain `seq`) |
| `GET /api/sync/state` | — | `200 application/octet-stream` (blob opaque) ; `404` si absent |
| `PUT /api/sync/state` | blob opaque ≤ 16 MiB | `200 null` |
| `PUT /api/sync/rendezvous/{id}` | `id` = 32 caractères hex ; corps = clés publiques du nouvel appareil, 1 o à 8 KiB | `200 null` ; gardé 10 min en mémoire |
| `GET /api/sync/rendezvous/{id}` | — | `200 application/octet-stream` ; `404` si inconnu ou expiré |

Trame : longueur `u32` big-endian suivie des octets du bloc ; trames concaténées, toute troncature
est une erreur.

Codes de `POST /api/sync/blocks` :

| Statut | Cas |
|---|---|
| 400 | trames tronquées, ou en-tête de bloc illisible |
| 409 | `chain moved: pull and retry` : le premier bloc ne prolonge pas la chaîne stockée (`seq` ≠ longueur, ou `prev_hash` ≠ BLAKE3 du dernier bloc ; genèse : `seq` 0, `prev_hash` nul), ou blocs envoyés non consécutifs. Le client tire (`GET ?since=`), refait ses blocs et réessaie. **Seul usage de 409 du protocole.** |
| 413 | aucune trame, bloc > 1 MiB, ou chaîne totale > 64 MiB |
| 500 | fichier de chaîne corrompu côté serveur |

Autres : `PUT state` > 16 MiB → `413` ; `PUT rendezvous` invalide → `400 bad rendezvous` ;
plus de 16 rendez-vous en attente par utilisateur → `429`.

Bloc (`mail-crypto/src/chain.rs`, big-endian) :
`version u8 (=1) | seq u64 | prev_hash [32] | epoch u64 | author [32] | kind u8 | payload_len u32 | payload | signature`.
`kind` : 0 Genesis, 1 AddMember, 2 RemoveMember, 3 Data. Hash d'un bloc = BLAKE3 de ses octets
complets. La signature (hybride, longueur fixe `SIGNATURE_LEN` de `mail-crypto/src/lib.rs`) couvre
tout ce qui précède. Chiffrement des charges, clés d'époque et appareil côté client :
`mail-crypto/src/sync.rs`, `mail-ffi/src/device_sync.rs` (client de référence de ces routes),
`docs/vault/README.md`.
