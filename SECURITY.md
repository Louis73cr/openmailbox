# Sécurité d'Open Mailbox

Ce document décrit ce que le chiffrement d'Open Mailbox protège, ce qu'il ne protège pas, et comment
signaler une vulnérabilité. Il s'appuie sur le code : `core/crates/mail-crypto` (primitives, coffre,
chaîne), `core/crates/mail-web` (serveur), `src/core/` (app mobile), `core/crates/mail-desktop`
(app GTK). Conception détaillée : [docs/vault/README.md](docs/vault/README.md) ; protocole HTTP :
[PROTOCOL.md](PROTOCOL.md) ; configuration du serveur : [INTEGRATIONS.md](INTEGRATIONS.md).

**Aucun audit externe n'a encore eu lieu.** Le projet est en développement actif ; les formats
peuvent encore changer.

## 1. Résumé

| Quoi | Protection | Activé par défaut |
|---|---|---|
| Base des mails sur le téléphone | SQLCipher, clé protégée par un coffre local (`src/core/vault.ts`) | Non : Réglages → Sécurité |
| Base des mails sur l'ordinateur (mode « Sur cet ordinateur ») | SQLCipher sous une phrase de passe (`mail-desktop/src/vault.rs`) | Non : Préférences → Sécurité |
| Mots de passe IMAP/SMTP sur le téléphone | Trousseau du système, `THIS_DEVICE_ONLY` (hors sauvegardes) ; en plus scellés sous la clé du coffre quand il est actif (`src/core/secrets.ts`) | Trousseau : oui |
| Mots de passe IMAP/SMTP sur le serveur `mail-web` | `secrets.enc` (XChaCha20-Poly1305) sous un coffre par utilisateur (`mail-web/src/secrets.rs`) | Oui (`SECRETS_ENCRYPTION=on`) |
| Synchronisation entre appareils (comptes, mots de passe, identités, signatures, réglages) | Chaîne chiffrée de bout en bout, signée, hybride post-quantique (`mail-crypto/src/chain.rs`, `sync.rs`) | Non : Réglages → Appareils |

Tout ce qui est chiffrement local et synchronisation est **optionnel**. Les mails eux-mêmes restent
chez le fournisseur (IMAP) ; ils ne sont jamais synchronisés par la chaîne.

## 2. Modèle de menace

### Couvert

- **Disque ou sauvegarde volés.** Base SQLCipher et mots de passe illisibles sans une méthode de
  déverrouillage (coffre actif). Sur le serveur, `secrets.enc` est illisible sans le mot de passe de
  connexion de l'utilisateur (ou sans `vault.key` pour les utilisateurs OIDC/proxy, voir §5).
- **Appareil volé ou perdu.** Côté synchro, un autre appareil le **révoque** : nouvelle clé d'époque
  remise aux seuls appareils restants, puis l'état courant est réécrit sous cette clé (§4).
  L'appareil retiré ne lit plus rien de nouveau. Il garde ce qu'il avait déjà déchiffré.
- **Stockage de synchro malveillant ou compromis.** Le serveur ne stocke que des blocs chiffrés et
  signés. Il ne peut ni lire, ni forger, ni réordonner, ni supprimer un bloc au milieu : tout bloc
  est vérifié par chaque client (`Chain::replay`). Il ne peut pas non plus ramener un appareil en
  arrière (avant une révocation) : chaque appareil garde la longueur et le hash de tête vérifiés, une
  chaîne plus courte ou qui bifurque est refusée (tests `rejects_rollback_and_fork_behind_known_head`,
  `saved_state_round_trip_and_rollback_refused`). Il peut seulement **retenir** les derniers blocs :
  l'interface affiche la date de la dernière synchro vérifiée.
- **« Récolter maintenant, déchiffrer plus tard » (ordinateur quantique).** L'échange de clé de la
  synchro est hybride X25519 + ML-KEM-768, les signatures Ed25519 + ML-DSA-65 ; le symétrique est en
  256 bits.

### Non couvert

- **Un serveur `mail-web` compromis pendant qu'il tourne.** Il relève l'IMAP en arrière-plan : il a
  besoin des mots de passe des boîtes en mémoire et les lit. Le chiffrement de `secrets.enc` protège
  le disque et les sauvegardes, pas un serveur en marche. La base des mails du serveur
  (`<DATA_DIR>/<utilisateur>/mail`) n'est **pas** chiffrée.
- **Le serveur inscrit comme appareil de la chaîne.** Si l'utilisateur l'inscrit (choix explicite),
  le serveur **lit toutes les données synchronisées**, mots de passe des boîtes compris, et y publie
  ses propres comptes. Sans inscription, il ne lit ni ne publie rien. Pour lui retirer l'accès :
  le révoquer depuis un autre appareil. Les apps affichent ce statut (`serverDeviceNotice`).
- **Le fournisseur de mail.** En IMAP, Gmail, iCloud, etc. lisent les mails stockés chez eux. En POP3
  (option par compte), les mails sont téléchargés puis supprimés du serveur (sauf « laisser sur le
  serveur ») ; POP3 passe toujours par TLS (`proto-pop3`).
- **Appareil rooté/jailbreaké ou logiciel malveillant local.** Il peut lire le trousseau, la mémoire
  de l'app et les fichiers déchiffrés.
- **Audit.** Aucun audit externe n'a encore eu lieu.

## 3. Algorithmes

| Usage | Algorithme | Bibliothèque (crate Rust) |
|---|---|---|
| Échange de clé (synchro) | X-Wing : X25519 + ML-KEM-768 | `x-wing` |
| Signatures (blocs de la chaîne) | Ed25519 **et** ML-DSA-65 : les deux doivent être valides (`VerifyingKey::verify`) | `ed25519-dalek` (`verify_strict`), `ml-dsa` |
| Chiffrement authentifié | XChaCha20-Poly1305, nonce aléatoire de 24 octets | `chacha20poly1305` |
| Dérivation de clés | HKDF-SHA-512, `info = "omb/v1/" ‖ étiquette` | `hkdf`, `sha2` |
| Phrase de passe, PIN, mot de passe de connexion (coffre) | Argon2id, m = 256 MiB, t = 3, p = 1 | `argon2` |
| Hash des blocs, empreinte des appareils | BLAKE3 | `blake3` |
| Phrase de récupération | BIP39, 24 mots anglais (256 bits) | `bip39` |
| Base de données locale | SQLCipher | `rusqlite` (SQLCipher embarqué) |
| Aléa | générateur du système | `getrandom` |

Toute la cryptographie est dans une seule crate Rust, `mail-crypto`, partagée par le mobile, le
bureau et le serveur. Aucune crypto en JavaScript. Les secrets sont effacés de la mémoire à leur
libération (`zeroize`).

**Coffre** (`mail-crypto/src/vault.rs`) : une clé aléatoire DEK (clé de la base ou des mots de passe)
est chiffrée par une clé de coffre VK, elle-même chiffrée une fois par méthode de déverrouillage
(« emplacement »). Chaque emplacement est lié à son numéro et à son type (AAD) : on ne peut pas les
permuter. Changer de méthode ne touche jamais la DEK. Le dernier emplacement ne peut pas être retiré,
et une passkey n'est jamais le seul.

## 4. Chaîne de synchronisation

- **Blocs.** Journal en ajout seul : `version | seq | hash précédent | époque | auteur | type |
  contenu | signature`. Types : genèse, ajout de membre, retrait de membre, données. Le hash d'un bloc
  est le BLAKE3 de ses octets ; la signature hybride couvre tout le reste. L'en-tête sert d'AAD aux
  parties chiffrées.
- **Ancre de confiance.** La genèse est signée par l'« appareil de secours », dérivé des 24 mots.
  Un appareil vérifie la chaîne contre cette ancre : le serveur ne peut pas substituer sa propre
  chaîne.
- **Époques.** Une clé d'époque aléatoire chiffre les données ; elle est encapsulée (X-Wing) pour
  chaque membre. Un nouvel appareil reçoit la clé courante ; il lit l'historique par la chaîne des
  clés (chaque clé d'époque contient la précédente, scellée).
- **Révocation.** Un bloc « retrait » ouvre une nouvelle époque dont la clé n'est encapsulée que pour
  les membres restants, suivi d'un bloc qui réécrit tout l'état courant sous cette clé
  (`Device::revoke`, `Chain::snapshot`).
- **L'appareil de secours ne peut pas être retiré** : avec les 24 mots, on peut toujours restaurer la
  chaîne et révoquer les autres appareils.
- **Les 24 mots ne sont jamais stockés** : affichés une fois à la création (un appareil révoqué qui
  les aurait gardés pourrait se réinscrire). À noter : le coffre local (mobile, bureau) a sa propre
  phrase de 24 mots, distincte de celle de la chaîne.
- **Ajout par QR.** Le nouvel appareil affiche un QR avec un identifiant de rendez-vous et l'empreinte
  BLAKE3 de ses clés publiques. Les clés complètes passent par le serveur (gardées 10 min en mémoire)
  et sont vérifiées contre l'empreinte. Les deux écrans affichent un **code de chaîne de 10 mots**
  (110 bits de l'ancre) à comparer : des codes égaux prouvent qu'il s'agit de la même chaîne. Tant
  que l'utilisateur n'a pas créé, restauré ou confirmé la chaîne, son contenu n'est pas appliqué.
- **Vérification par le serveur.** Le serveur vérifie chaque bloc ajouté comme un client, sans aucun
  secret : signatures des membres, époques, règles d'appartenance, genèse épinglée
  (`mail-web/src/sync.rs`, `Chain::verify_next`). Un bloc forgé est refusé avant d'être stocké. Les
  clients revérifient tout de leur côté.
- **Conflits.** Par champ, la dernière écriture **dans l'ordre de la chaîne** gagne (numéro de bloc,
  puis position dans le bloc). L'horloge fournie par l'auteur est ignorée (test
  `forged_clock_cannot_pin_a_value`).

## 5. Déverrouillage par plateforme

### Mobile (iOS, Android)

| Méthode | Fonctionnement |
|---|---|
| Clé de l'appareil (défaut quand le coffre est activé) | Clé dans le trousseau du système (`AFTER_FIRST_UNLOCK_THIS_DEVICE_ONLY`), sans demande à l'ouverture |
| Biométrie | Clé du trousseau derrière l'invite biométrique du système (`requireAuthentication`) |
| PIN (6 chiffres minimum) | KEK = HKDF(Argon2id(PIN) ‖ secret de 32 octets gardé dans le trousseau). **10 échecs : coffre, base, mots de passe et état de synchro effacés** |
| Phrase de passe (12 caractères minimum) | Argon2id |
| Passkey (en plus d'une autre méthode, jamais seule) | KEK = HKDF(sortie WebAuthn PRF sur un sel aléatoire propre à la passkey) |
| 24 mots de récupération | Dernier recours ; remet le compteur de PIN à zéro et permet de choisir une nouvelle méthode |

### Bureau (Ubuntu, GTK)

Phrase de passe (12 caractères minimum, Argon2id), clé optionnelle dans le trousseau de session
(libsecret) pour ne pas la retaper, 24 mots de récupération optionnels. Pas de PIN : sans trousseau
matériel, un PIN se casserait hors ligne en quelques secondes.

### Web et serveur (`mail-web`)

- **Utilisateurs à mot de passe** : le mot de passe de connexion ouvre leur coffre (Argon2id) ; la
  clé reste en mémoire pendant la session et le coffre est reverrouillé à la dernière déconnexion.
  Après un redémarrage du serveur, il faut se reconnecter (`401 sign in again`).
- **Utilisateurs OIDC, proxy, mono-utilisateur** : leur coffre est ouvert par le fichier serveur
  `vault.key` (32 octets, 0600). Il protège une sauvegarde ou un dossier copié **sans** ce fichier,
  pas un serveur compromis.
- **Passkey** (utilisateurs à mot de passe uniquement, en plus du mot de passe) : la sortie PRF ouvre
  un emplacement du coffre ; le serveur ne vérifie aucune signature WebAuthn, c'est le déchiffrement
  qui fait preuve. La sortie PRF n'est ni journalisée ni conservée.
- Le navigateur n'est pas membre de la chaîne : il passe par l'appareil du serveur (§2).

**Passkeys et Bitwarden** : Bitwarden ne renvoie pas encore la sortie PRF ; l'ajout est refusé avec
un message. Gestionnaires compatibles : iCloud Keychain, Google Password Manager, 1Password, Proton
Pass, Keeper, Windows Hello, clés de sécurité.

## 6. Ce que voit le serveur

| Donnée | Serveur sans inscription dans la chaîne | Serveur inscrit |
|---|---|---|
| Blocs de la chaîne (comptes, mots de passe, réglages synchronisés) | Chiffrés : taille, nombre, auteur (empreinte), époque, type de bloc | **En clair** |
| Clés publiques des appareils (rendez-vous QR) | Oui | Oui |
| Mots de passe IMAP/SMTP des comptes ajoutés sur ce serveur | Oui, en mémoire pendant la session ; chiffrés sur disque | Oui |
| Mails des comptes relevés par ce serveur | Oui, base non chiffrée | Oui |
| Mails des comptes relevés seulement par le téléphone ou l'ordinateur | Non | Non |
| Mot de passe de connexion | Hachage Argon2id (`.auth/users.json`) | Idem |
| Jetons de session | Hachés (SHA-256), jamais en clair sur disque | Idem |
| Adresse IP des échecs de connexion | Journalisée sur stderr | Idem |

## 7. Serveur : authentification et déploiement

### Authentification

- **OIDC navigateur** : flux *authorization code* + PKCE S256, `state` et `nonce` vérifiés ; jeton
  d'ID vérifié (signature, `iss`, `aud`, `exp`, `sub`, `nonce`). Jetons d'accès bearer : clés RSA/EC
  du JWKS de l'émetteur uniquement (pas de HS256), `iss` exact, `aud` contenant le client ID.
  Fournisseur en https obligatoire (http seulement vers localhost).
- **Sessions** : jetons aléatoires de 256 bits, durée **absolue** jamais prolongée : 30 jours
  (mot de passe), 7 jours (OIDC navigateur). Une session par mot de passe tombe au changement de
  mot de passe. Révocation : `mail-web session revoke <dossier>|--all`.
- **Cookies** `__Host-omw_session` (`HttpOnly; Secure; SameSite=Strict`) et `__Host-omw_oidc`
  (pendant le flux OIDC) : HTTPS obligatoire.
- **Limitation** : 10 échecs de connexion par adresse (IPv6 par /64), puis un toutes les 30 s
  (`429`), vérifié avant le mot de passe ; ~1 s de délai par échec ; 2 calculs Argon2id à la fois ;
  corps ≤ 64 KiB sur les routes de connexion ; 20 connexions OIDC en cours au plus par adresse.
- **`TRUSTED_PROXIES`** : seuls ces proxys peuvent fournir `USER_HEADER`, `X-Forwarded-For`,
  `X-Ingress-Path`, `X-Forwarded-Prefix` ; ces en-têtes sont retirés des autres requêtes. Le serveur
  refuse de démarrer avec `USER_HEADER` sans `TRUSTED_PROXIES`, et avec `SINGLE_USER` en même temps
  qu'OIDC, `PUBLIC_URL` ou des utilisateurs à mot de passe.
- **Espaces de noms** : chaque source d'identité a ses propres dossiers (`<nom>`, `oidc-<hash de
  l'issuer>-<sub>`, `proxy-<nom>`) : un même nom venu de deux sources désigne deux personnes.
- **En-têtes** : `X-Content-Type-Options: nosniff` partout ; pages HTML avec une CSP
  (`script-src 'self' 'nonce-…'`, `object-src 'none'`, `base-uri 'none'`,
  `frame-ancestors 'self'` + `FRAME_ANCESTORS`). Pièces jointes servies avec CSP `sandbox` (sauf PDF).
  Routes à corps brut : types de formulaire et requêtes `Sec-Fetch-Site: cross-site|same-site`
  refusés (`415`).
- **Proxy d'images** (`/api/image`, authentifié) : https seulement, à chaque redirection (4 au plus) ;
  l'hôte doit se résoudre vers des IP publiques uniquement (privées, loopback, lien-local, CGNAT, ULA,
  IPv4 dans IPv6, etc. refusées) et la connexion va à ces adresses vérifiées, sans seconde
  résolution ; `image/*` seulement, ≤ 10 MiB, 10 s.

### Déploiement sûr

- [ ] **HTTPS uniquement** devant le serveur (les cookies `__Host-` et `Secure` l'exigent). Le port
      8080 ne doit pas être exposé en clair.
- [ ] **`TRUSTED_PROXIES`** = l'adresse ou le réseau de votre reverse proxy, et rien de plus large.
      Sans lui, les limites de connexion et les journaux voient l'IP du proxy.
- [ ] **`FRAME_ANCESTORS`** : uniquement les sites qui doivent afficher le webmail dans un cadre
      (OpenCloud, Nextcloud). Vide sinon.
- [ ] **`LOGIN_PASSWORD`, `LOGIN_PASSKEY`, `LOGIN_OIDC`** : mettre `off` les méthodes inutilisées.
- [ ] **`SECRETS_ENCRYPTION`** : laisser `on`.
- [ ] **Sauvegardes et `vault.key`** : une sauvegarde qui contient `vault.key` (dans `DATA_DIR`, ou
      `VAULT_KEY_DIR`) ouvre les coffres des utilisateurs OIDC/proxy/mono-utilisateur. Choisir
      consciemment : l'exclure (et la sauvegarder à part, sinon ces coffres sont perdus) ou
      l'inclure (et protéger la sauvegarde comme le serveur). `VAULT_KEY_DIR` permet de la placer
      hors du volume de données.
- [ ] Faire lire la ligne `mail-web: authentication failure user="…" ip=…` par CrowdSec ou fail2ban.
- [ ] Ne pas inscrire l'appareil du serveur dans la chaîne si le serveur ne doit pas lire les données
      synchronisées.

## 8. Migration des données en clair

- **Base locale** (`mail-store/src/lib.rs`) : activer le chiffrement copie la base vers un fichier
  chiffré (`sqlcipher_export`), rouvre la copie et la vérifie (version, `quick_check`, nombre de
  tables), puis seulement la renomme par-dessus l'original. L'original n'est pas touché avant. La
  désactivation fait l'inverse, avec la même vérification. Un échec laisse la base dans son état
  précédent.
- **Mots de passe du serveur** (`mail-web/src/secrets.rs`) : passer de `secrets.json` à
  `secrets.enc` (ou l'inverse) supprime l'ancien fichier seulement quand le nouveau se relit
  identique.
- **Mobile** : à l'ouverture du coffre, chaque mot de passe du trousseau est réécrit scellé ; à la
  désactivation, il est réécrit en clair dans le trousseau.

## 9. Tests et vérifications

- **Vecteurs officiels** (`mail-crypto/tests/crypto.rs`) : X-Wing (draft-connolly-cfrg-xwing-kem),
  ML-DSA-65 (génération de clé IETF LAMPS, NIST ACVP sigGen/sigVer), Ed25519 (RFC 8032), BIP39,
  XChaCha20-Poly1305 (draft-irtf-cfrg-xchacha-03), Argon2id (contrôlé contre OpenSSL 3.5),
  HKDF-SHA-512 (Wycheproof + OpenSSL 3.5), BLAKE3.
- **Rejets** : signature hybride avec une seule moitié valide ; emplacement de coffre déplacé ;
  bloc falsifié, réordonné, avec trou de séquence ou mauvais hash précédent ; mauvaise genèse ;
  auteur non membre ; époque périmée ; retour en arrière ou bifurcation ; membre hostile qui ne doit
  pas bloquer les autres (`mail-crypto/src/chain/tests.rs`, `src/sync/tests.rs`).
- **Entrées aléatoires** : `tests/random_inputs.rs` envoie des octets aléatoires et mutés à chaque
  parseur d'entrée non fiable (doit renvoyer une erreur, jamais paniquer). Exécuté avec
  `cargo test --workspace` en CI.
- **Fuzzing** : cibles `cargo-fuzz` `block`, `frames`, `qr` dans `mail-crypto/fuzz` (nightly). Elles
  **ne tournent pas en continu** ni en CI.

## 10. Limites connues

- **Limite de 10 essais du PIN appliquée par l'app**, pas par le matériel : le compteur et le secret
  lié au PIN sont dans le trousseau. Quelqu'un qui extrait le trousseau et `vault.json` (appareil
  rooté) peut tester des PIN hors ligne, freiné seulement par Argon2id (256 MiB par essai). Un PIN
  court reste faible dans ce cas ; préférer une phrase de passe ou la biométrie.
- **Cache des pièces jointes en clair sur le mobile** : une pièce jointe ouverte ou transférée est
  écrite en clair dans le dossier cache de l'app (`attachments`), qui n'est pas effacé par la remise
  à zéro du coffre.
- **Réglages de l'app mobile non chiffrés** (identités, signatures, préférences) : stockés dans MMKV
  sans clé, même coffre actif.
- **Base des mails du serveur non chiffrée** (§2).
- **Sessions OIDC non revérifiées avant 7 jours** : un compte désactivé chez le fournisseur garde sa
  session jusqu'à son expiration. Pour couper tout de suite : `mail-web session revoke <dossier>`.
- **Hachage des mots de passe de connexion** (`.auth/users.json`) : paramètres par défaut du crate
  `argon2` (Argon2id, 19 MiB, t = 2), plus faibles que ceux du coffre. Avec le dossier de données
  volé, c'est ce hachage-là qu'on attaque pour retrouver le mot de passe.
- **`vault.key`** : protège les sauvegardes et un dossier copié, pas un serveur compromis.
  Une vraie protection pour les utilisateurs OIDC demanderait une clé en KMS/TPM ou un secret par
  utilisateur.
- **CSP avec `'unsafe-eval'`** : le lecteur web construit une fonction avec `new Function`.
  `img-src` et `style-src` sont larges parce que les corps de mails s'affichent dans une iframe
  `srcdoc` (qui ajoute sa propre politique, plus stricte).
- **Révocation de session concurrente** : une révocation qui arrive entre la lecture et l'écriture
  du fichier de sessions par une connexion peut être perdue.
- **Clé d'époque erronée mais bien formée** : un membre hostile qui encapsule une mauvaise clé n'est
  pas détecté sur le bloc lui-même, seulement via les blocs de données illisibles
  (`Chain::unreadable`). Remède : révoquer ce membre.
- **Taille de l'état synchronisé** : la réécriture après révocation tient en un seul bloc, limité à
  1 MiB par le serveur.
- **Le serveur peut retenir des blocs** (pas les falsifier) : seule la date de dernière synchro
  vérifiée le signale.
- **Aucun audit externe n'a encore eu lieu.**

## 11. Signaler une vulnérabilité

Merci de **ne pas** ouvrir d'issue publique. Utilisez le signalement privé de GitHub sur le dépôt
[Louis73cr/openmailbox](https://github.com/Louis73cr/openmailbox) : onglet **Security** →
**Report a vulnerability**
([lien direct](https://github.com/Louis73cr/openmailbox/security/advisories/new)).

Indiquez la version ou le commit, la plateforme (iOS, Android, bureau, serveur), les étapes pour
reproduire et l'impact.
