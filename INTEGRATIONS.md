# Intégrations : Home Assistant, OpenCloud, Nextcloud

Le serveur `mail-web` (image `web/Dockerfile`) sert le webmail et l'API des apps mobile et bureau.
Protocole : [PROTOCOL.md](PROTOCOL.md).

## Variables d'environnement

| Variable | Défaut | Rôle |
|---|---|---|
| `MODE` | `full` | `full` (webmail + API), `back` (API seule), `front` (webmail, API distante) |
| `REMOTE_API` | | Mode `front` : serveur distant (`https://…`, http seulement vers localhost). `/api/*` et `/.well-known/openmailbox` y sont relayés (SSE et envois compris), même origine, sans CORS |
| `WEB_DIR` | `/web` | Build web. Vide = pas de webmail (comme `MODE=back`) |
| `DATA_DIR` | `/data` | Comptes, mails, sessions |
| `LISTEN` | `0.0.0.0:8080` | |
| `USER_HEADER` | | En-tête du reverse proxy qui nomme l'utilisateur (`x-authentik-username`, `x-remote-user-name`) |
| `TRUSTED_PROXIES` | | IP ou réseaux (`172.30.32.2`, `10.0.0.0/8`) dont on croit `USER_HEADER`, `X-Ingress-Path`, `X-Forwarded-Prefix` et `X-Forwarded-For` (adresse cliente des limites de connexion et des journaux). **Obligatoire avec `USER_HEADER`** : le serveur refuse de démarrer sans. Derrière Traefik : le réseau de Traefik |
| `SINGLE_USER` | | Aucun login (usage local). Ignoré si `USER_HEADER` est défini : sans l'en-tête, `401`. **Refusé au démarrage** avec OIDC, `PUBLIC_URL` ou des utilisateurs serveur (toute requête anonyme serait cet utilisateur) |
| `OIDC_ISSUER` | | Issuer exact du fournisseur, https |
| `OIDC_CLIENT_ID` | | Client OIDC ; `aud` des jetons doit le contenir |
| `OIDC_CLIENT_SECRET` | | Client confidentiel (HTTP Basic). Vide = client public, PKCE seul |
| `OIDC_NAME` | hôte de l'issuer | Libellé du bouton : « Se connecter avec `<OIDC_NAME>` » (page `/login`, et `oidc.name` de `/api/auth-config` et `/.well-known/openmailbox` pour les apps) |
| `OIDC_AUTO_REDIRECT` | `false` | `true` : `/login` envoie directement chez le fournisseur quand c'est la seule méthode proposée ; jamais après un échec (retour sur `/login?error=oidc`, message affiché) |
| `LOGIN_PASSWORD` | `auto` | Connexion par mot de passe. `auto` : proposée s'il existe des utilisateurs serveur (`mail-web user add`) ; `on` : toujours ; `off` : masquée **et** `POST /api/login` par mot de passe refusé (`403`) |
| `LOGIN_PASSKEY` | `auto` | Passkeys. `auto` : proposées si un utilisateur serveur en a ajouté une ; `off` : masquées et routes passkey refusées (`403`) |
| `LOGIN_OIDC` | `auto` | Connexion OIDC dans le navigateur. `auto` : proposée si `OIDC_*` et `PUBLIC_URL` sont définis ; `on` : idem mais refus de démarrer sans eux ; `off` : bouton masqué et `/api/oidc/*` en `404` (les jetons bearer OIDC des apps restent acceptés) |
| `SYNC_HISTORY` | `all` | `all` : le serveur télécharge toute l'histoire de chaque boîte (en tâche de fond, par lots de 50) ; `recent` : les 30 derniers jours, les plus anciens à la demande, comme les apps |
| `SIGNUP` | `on` | Création d'un espace à la première connexion. `on` : tout utilisateur connecté ; `oidc` : seulement les utilisateurs du fournisseur OIDC, qui décide donc qui a droit à un compte (Authentik : lier un groupe à l'application) ; `off` : aucun nouvel espace (`403`). Les utilisateurs `mail-web user add`, `SINGLE_USER` et les espaces existants passent toujours |
| `OIDC_DISCOVERY_URL` | `<issuer>/.well-known/openid-configuration` | Pour Nextcloud (`…/index.php/.well-known/openid-configuration`) |
| `PUBLIC_URL` | | Adresse publique (`https://mail.example.org`) : active la connexion OIDC dans le navigateur, redirect URI `<PUBLIC_URL>/api/oidc/callback` |
| `FRAME_ANCESTORS` | | Sites autorisés à afficher le webmail dans un cadre, séparés par des espaces. Toujours `frame-ancestors 'self'` en plus |
| `BASE_PATH` | | Sous-chemin fixe (`/mail`) quand le proxy le retire sans l'annoncer |
| `SECRETS_ENCRYPTION` | `on` | `off` : mots de passe IMAP/SMTP en clair dans `secrets.json` (0600) au lieu de `secrets.enc`. Le changement migre les mots de passe au déverrouillage suivant |
| `SERVER_NAME` | `Open Mailbox` | Nom annoncé par `/.well-known/openmailbox` (plus le nom d'hôte du conteneur) |
| `VAULT_KEY_DIR` | `DATA_DIR` | Emplacement de `vault.key` |

## Modes

```sh
# Webmail + API
docker run -p 8080:8080 -v mail:/data openmailbox-web
# API seule (apps mobile/bureau)
docker run -p 8080:8080 -v mail:/data -e MODE=back openmailbox-web
# Webmail seul, données sur un autre serveur
docker run -p 8080:8080 -e MODE=front -e REMOTE_API=https://mail.example.org openmailbox-web
```

En mode `front`, le login se fait sur le serveur distant (mot de passe, ou OIDC avec le `PUBLIC_URL`
du serveur distant égal à l'adresse du front, car le callback passe par le front).

## Sous-chemin

Le build Docker est fait avec `OMW_WEB_BASE=/__omw_base__` ; le serveur remplace ce marqueur par le
préfixe courant dans la page et les bundles. Le préfixe vient de `BASE_PATH`, ou des en-têtes
`X-Ingress-Path` (Home Assistant) / `X-Forwarded-Prefix` (Traefik `StripPrefix`) envoyés par un
proxy de `TRUSTED_PROXIES`. Le proxy doit retirer le préfixe avant de transmettre.

## Home Assistant

Ce dépôt est un dépôt d'apps Home Assistant : ajouter `https://github.com/Louis73cr/openmailbox`
dans Paramètres > Apps > Dépôts. Supervisor lit [`repository.yaml`](repository.yaml) à la racine et
trouve l'app dans [`ha/openmailbox`](ha/openmailbox) (il cherche les `config.yaml` à toute
profondeur ; aucun autre fichier `config.yaml|yml|json` ne doit exister dans le dépôt). L'image de base
`ghcr.io/louis73cr/openmailbox-web:<version>` (amd64 + arm64) est publiée par
[`.github/workflows/web-image.yml`](.github/workflows/web-image.yml) à chaque push sur `web`, avec la
`version` de `ha/openmailbox/config.yaml` : changer la version là, dans le `FROM` et le label du
`Dockerfile` de l'app ensemble.

- Barre latérale (ingress) : l'utilisateur Home Assistant (`X-Remote-User-Name`, cru seulement
  depuis le Supervisor `172.30.32.2`). Mails dans `/data/mail/<nom>/`.
- Port 8080 (fermé par défaut) : apps mobile/bureau et navigateurs hors Home Assistant, avec OIDC
  ou des utilisateurs serveur (`mail-web user add <nom>` dans le conteneur). Le mettre derrière HTTPS.
- Options : `mode`, `remote_api`, `public_url`, `oidc_*`, `login_*`, `frame_ancestors`,
  `secrets_encryption`, `server_name`. `mail-web` lit `/data/options.json` lui-même.

## OIDC

Côté fournisseur, un client avec :
- redirect URI `https://mail.example.org/api/oidc/callback` (navigateur, avec `PUBLIC_URL`) et
  `http://127.0.0.1/callback` (app bureau, port variable : loopback) ;
- scopes `openid profile email` (+ `offline_access` pour l'app bureau) ;
- des jetons d'accès **JWT** dont `aud` contient le client ID (le bureau envoie le jeton d'accès).

Un utilisateur OIDC est identifié par l'issuer et son `sub` (stable), pas par son nom : ses mails
sont dans `<DATA_DIR>/oidc-<hash de l'issuer>-<sub>/`. Utilisateurs OIDC, serveur (`<nom>`) et proxy
(`proxy-<nom>`) sont toujours distincts, même à nom égal. `OIDC_USER_CLAIM` n'existe plus (ignoré,
avec un avertissement). Sessions navigateur OIDC : 7 jours fixes, puis reconnexion chez le
fournisseur (un compte désactivé dans l'IdP perd l'accès au plus tard alors ; pour couper tout de
suite : `mail-web session revoke <dossier>`).

Page `/login` : avec OIDC navigateur, le bouton « Se connecter avec `<OIDC_NAME>` » est en tête ;
mot de passe et passkey n'apparaissent que s'ils sont actifs (`LOGIN_*`), repliés sous « Autre
méthode » quand OIDC est là aussi. Exemple Authentik sans utilisateurs serveur :

```sh
OIDC_ISSUER=https://auth.example.org/application/o/openmailbox/
OIDC_CLIENT_ID=openmailbox
PUBLIC_URL=https://mail.example.org
OIDC_NAME="Croci Connect"
OIDC_AUTO_REDIRECT=true
LOGIN_PASSWORD=off
LOGIN_PASSKEY=off
TRUSTED_PROXIES=172.16.0.0/12   # réseau de Traefik
```

## Sessions et sécurité des connexions

- Sessions : 30 jours fixes (mot de passe), 7 jours (OIDC navigateur), jamais prolongées.
  `mail-web session list` (dossier, type, expiration) ; `mail-web session revoke <dossier>` ou
  `revoke --all` : le serveur en cours le voit à la requête suivante.
- `mail-web user passwd <nom>` demande l'ancien mot de passe et rechiffre le coffre : mots de passe
  IMAP gardés, passkeys et appareil de synchro du serveur conservés. Ancien mot de passe oublié
  (laisser vide) : le coffre est mis de côté à la connexion suivante.
- Échecs de connexion : 10 par adresse, puis un toutes les 30 s (`429`). Chaque échec écrit sur
  stderr une ligne `mail-web: authentication failure user="<nom>" ip=<adresse>`. CrowdSec : un
  parser sur ce motif (`authentication failure user=%{QUOTEDSTRING:user} ip=%{IP:source_ip}`) +
  le scénario de brute-force HTTP ; l'adresse est la vraie adresse cliente si `TRUSTED_PROXIES`
  contient Traefik.
- Pages HTML : CSP `script-src 'self' 'nonce-…'`, cookies `__Host-omw_session` /
  `__Host-omw_oidc` (HTTPS requis), `X-Content-Type-Options: nosniff` partout.

## Le serveur comme appareil de synchro

La chaîne de synchro (`/api/sync/*`) est stockée sur le serveur sans qu'il puisse la lire. Mais
si l'utilisateur **inscrit l'appareil du serveur** dans sa chaîne (Réglages → Appareils du
webmail ou de l'app bureau, ou un téléphone qui scanne le QR du serveur), le serveur devient un
appareil comme les autres : **il lit toutes les données synchronisées** (comptes, mots de passe
des boîtes mail, réglages) et **publie** les comptes qu'il connaît, mots de passe compris, pour
que les téléphones les reçoivent. C'est optionnel : sans inscription, rien n'est lu ni publié.
Pour retirer cette confiance : révoquer l'appareil du serveur depuis un autre appareil. Détails :
[PROTOCOL.md §8](PROTOCOL.md), [docs/vault/README.md](docs/vault/README.md).

## OpenCloud

1. **Menu** : app web *External Sites*, dans `apps.yaml` :
   ```yaml
   external-sites:
     config:
       sites:
         - name: Mail
           url: https://mail.example.org
           target: embedded
           icon: mail
   ```
2. **CSP d'OpenCloud** (fichier `PROXY_CSP_CONFIG_FILE_LOCATION`) : ajouter
   `https://mail.example.org` à `frame-src`.
3. **Côté mail-web** : `FRAME_ANCESTORS=https://cloud.example.org`.
4. **SSO** : enregistrer un client dans l'IdP intégré (`idp.clients`, `aud` = client ID), puis
   `OIDC_ISSUER=https://cloud.example.org`, `OIDC_CLIENT_ID=<id>`, `PUBLIC_URL`. Ses jetons
   d'accès doivent contenir `sub` (toujours le cas). Avec un IdP externe (Keycloak, Authentik)
   partagé par OpenCloud et mail-web, pointer les deux vers lui.

## Nextcloud

1. **Menu** : app officielle *External sites* (`external`), lien `https://mail.example.org`,
   « Ouvrir dans un cadre ». La CSP de Nextcloud autorise déjà les cadres vers ces sites.
2. **Côté mail-web** : `FRAME_ANCESTORS=https://cloud.example.org`.
3. **SSO**, au choix :
   - IdP partagé : Nextcloud via *user_oidc*, mail-web via `OIDC_ISSUER` du même IdP ;
   - Nextcloud comme IdP (app *oidc*) : créer un client, activer les jetons d'accès **JWT** pour
     ce client, puis `OIDC_ISSUER=<issuer exact du document de découverte>` et
     `OIDC_DISCOVERY_URL=https://cloud.example.org/index.php/.well-known/openid-configuration`.

## Cadre et cookies : même site obligatoire

Le cookie de session est `SameSite=Strict` (et `Secure`). Dans un cadre, le navigateur ne l'envoie
que si le webmail et le cloud sont du **même site** : `mail.example.org` + `cloud.example.org`
fonctionnent, `mail.example.org` + `cloud.autre.net` non (le webmail resterait sur la page de
login). Le bouton OIDC de `/login` ouvre la connexion en pleine page (les IdP refusent en général
d'être affichés dans un cadre) ; une fois connecté, le cadre fonctionne.

## Passkeys (déverrouillage par WebAuthn PRF, optionnel)

Une passkey peut **s'ajouter** à la méthode existante (mot de passe de connexion côté webmail ; PIN,
phrase de passe ou biométrie dans les apps), jamais la remplacer : la sortie PRF de la passkey
(32 octets) ouvre un emplacement du coffre (`KEK = HKDF(prf, "omb/v1/vault/kek/prf")`, sel aléatoire
par passkey). Gestionnaires compatibles : iCloud Keychain, Google Password Manager, 1Password,
Proton Pass, Keeper, Windows Hello, clés de sécurité. Bitwarden ne renvoie pas encore la sortie PRF :
l'ajout est refusé avec un message.

- **Webmail** : rien à configurer. Le domaine du webmail est le *relying party* ; Réglages →
  Sécurité (mot de passe redemandé) pour ajouter, lister, retirer ; `/login` → « Déverrouiller
  avec une passkey ». Comptes à mot de passe du serveur uniquement (OIDC/proxy : coffre à clé
  serveur). `mail-web user passwd` les garde (l'ancien mot de passe rechiffre le coffre) ; seulement
  si l'ancien est oublié, le coffre est réinitialisé et les passkeys sont à rajouter.
- **Apps iOS (18+) / Android (9+)** : un domaine **fixe**, choisi au build :
  `PASSKEY_RP_ID=passkeys.example.org eas build …` (sans lui, l'option est masquée). Ce domaine sert
  ces deux fichiers en HTTPS (`application/json`, sans redirection) **et rien d'autre** : une page web
  de ce domaine pourrait demander ces mêmes passkeys, et qui modifie ces fichiers autorise une
  autre app à le faire.

`https://passkeys.example.org/.well-known/apple-app-site-association` (`<TEAMID>` = Team ID Apple,
bundle `ios.bundleIdentifier` de `app.config.ts`) :

```json
{ "webcredentials": { "apps": ["<TEAMID>.com.soluce.openmailbox"] } }
```

`https://passkeys.example.org/.well-known/assetlinks.json` (paquet `android.package` de
`app.config.ts` ; empreinte SHA-256 du certificat de signature, `eas credentials` ou Play Console) :

```json
[{
  "relation": ["delegate_permission/common.handle_all_urls", "delegate_permission/common.get_login_creds"],
  "target": {
    "namespace": "android_app",
    "package_name": "com.soluce.openmailbox",
    "sha256_cert_fingerprints": ["AA:BB:…"]
  }
}]
```

Android garde `assetlinks.json` en cache jusqu'à 24 h ; Apple passe par son CDN (associated domains).
