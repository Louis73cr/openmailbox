# Open Mailbox web: Expo web build + Rust mail core behind an HTTP bridge (core/crates/mail-web).
# docker build -f web/Dockerfile -t openmailbox-web .
#
# The server keeps each user's accounts, passwords and mail in /data/<user>/; the web build and
# the desktop app ("Serveur Open Mailbox") are clients of it and see the same state.
# Sign-in, any combination:
#   - its own users: docker exec -it <container> mail-web user add|passwd|remove <name>
#     (argon2id hashes in /data/.auth/users.json, 30-day sessions in /data/.auth/sessions.json;
#     the web build shows /login, the desktop sends the session token)
#   - OIDC (e.g. Authentik): OIDC_ISSUER (exact issuer URL) + OIDC_CLIENT_ID (public client used by
#     the desktop: authorization code + PKCE, redirect http://127.0.0.1:<port>/callback, scopes
#     openid profile email offline_access); the user is the token's preferred_username
#   - a sign-in proxy (Authentik forward-auth): USER_HEADER=x-authentik-username; only set it when
#     every request goes through that proxy, since the header is trusted as is
#   - SINGLE_USER=<name>: no sign-in at all (local use only)
# A server user and an OIDC user with the same name share the same mail.
# Other variables: DATA_DIR (/data), WEB_DIR (/web), LISTEN (0.0.0.0:8080).
FROM node:22-bookworm AS front
WORKDIR /app
COPY package.json yarn.lock .yarnrc.yml ./
COPY .yarn .yarn
COPY modules/mail-core/package.json modules/mail-core/
COPY patches patches
RUN corepack enable && yarn install --immutable
COPY . .
RUN npx expo export -p web

FROM rust:1.99-bookworm AS core
WORKDIR /src
COPY core .
RUN RUSTUP_TOOLCHAIN=1.99.1 cargo build --release -p mail-web

FROM debian:bookworm-slim
RUN useradd -r -u 1000 mail-web && mkdir /data && chown mail-web /data
COPY --from=core /src/target/release/mail-web /usr/local/bin/mail-web
COPY --from=front /app/dist /web
USER mail-web
VOLUME /data
EXPOSE 8080
CMD ["mail-web"]
