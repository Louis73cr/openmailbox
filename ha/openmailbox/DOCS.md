# Open Mailbox

Webmail IMAP/SMTP dans la barre latérale de Home Assistant, et serveur des apps Open Mailbox
mobile et bureau. Guide complet : `INTEGRATIONS.md` à la racine du dépôt.

## Modes

| `mode`  | Barre latérale (ingress) | Port 8080 |
|---------|--------------------------|-----------|
| `full`  | webmail                  | webmail + API |
| `back`  | rien                     | API pour les apps mobile/bureau |
| `front` | webmail                  | webmail ; l'API est celle de `remote_api` |

## Utilisateurs

- **Barre latérale** : l'utilisateur Home Assistant connecté (son nom d'utilisateur) ; chacun a ses
  propres comptes mail dans `/data/mail/proxy-<nom>/` (un ancien dossier `/data/mail/<nom>/` y est
  déplacé au premier accès). Aucun mot de passe en plus.
- **Port 8080** (apps, navigateur hors Home Assistant) : OIDC (`oidc_issuer`, `oidc_client_id`,
  et `public_url` pour la connexion dans le navigateur), ou des utilisateurs propres au serveur :
  `docker exec -it addon_<id>_openmailbox mail-web user add <nom>`. Utilisateurs Home Assistant,
  OIDC et serveur sont distincts même s'ils portent le même nom (chacun ses mails).
- Page de connexion : `oidc_name` (libellé du bouton), `oidc_auto_redirect`, `login_password`,
  `login_passkey`, `login_oidc` (`auto`/`on`/`off`, voir INTEGRATIONS.md). `signup` (`on`/`oidc`/`off`) : qui peut obtenir un compte à sa première connexion.
- En mode `front`, il faut se connecter au serveur distant (mot de passe ou OIDC de ce serveur).

Le port 8080 est fermé par défaut : choisissez un port dans l'onglet Réseau pour l'ouvrir. Mettez-le
derrière un reverse proxy HTTPS avant de l'exposer à Internet (cookies `Secure`).

## Sécurité

- L'en-tête d'utilisateur n'est cru que s'il vient du Supervisor (172.30.32.2).
- `secrets_encryption` (activé) chiffre les mots de passe IMAP/SMTP au repos ; désactivé, ils sont
  en clair dans `secrets.json` (0600). Le changement migre les mots de passe existants.
- `frame_ancestors` : sites autorisés à afficher le webmail dans un cadre (OpenCloud, Nextcloud).

## Architectures

amd64 et aarch64 (Raspberry Pi 4/5 en 64 bits). Pas d'armv7.
