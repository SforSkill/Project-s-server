# Changelog

Toutes les versions de `Project-s-server`. Format : [Keep a Changelog](https://keepachangelog.com/fr/1.1.0/), versions [SemVer](https://semver.org/lang/fr/).

## [0.5.0](https://github.com/SforSkill/Project-s-server/compare/v0.4.0...v0.5.0) (2026-12-09)


### Features

* serveur officiel piloté par le Core (tickets, allocation, présence, résultat) ([#17](https://github.com/SforSkill/Project-s-server/issues/17)) ([96bf8c0](https://github.com/SforSkill/Project-s-server/commit/96bf8c097dd687860cd67a7e7f064febd51fba7a))

## [0.4.0](https://github.com/SforSkill/Project-s-server/compare/v0.3.0...v0.4.0) (2026-12-09)


### Features

* **admin:** public /heartbeat with the protocol's ServerHeartbeat ([#20](https://github.com/SforSkill/Project-s-server/issues/20)) ([c1cd61f](https://github.com/SforSkill/Project-s-server/commit/c1cd61f64e912567067b0c71bb5ae0d78bc4422c))
* **identity:** tickets du Core vérifiés et identités écrites à côté du replay ([#15](https://github.com/SforSkill/Project-s-server/issues/15)) ([da99491](https://github.com/SforSkill/Project-s-server/commit/da994916cb0bb4b9480efee26b7777a8ef27edbf))
* **server:** exporte SessionLaunch (sessions lancées par le client) ([20a9334](https://github.com/SforSkill/Project-s-server/commit/20a9334281c8486df7a4068bc55e54e4fbcf4edf))
* **server:** session de relecture (--playback), spectateurs ([fbf9fc0](https://github.com/SforSkill/Project-s-server/commit/fbf9fc08cc2bbfe359d11591a7e157aae04bd9ee))
* **server:** sessions Replay & Retry et scénarios, hash d'état natif, replays signés ([8d64906](https://github.com/SforSkill/Project-s-server/commit/8d649061ae860f5687b1249d8c9f116ab8bbaf6d))
* **server:** sessions Replay & Retry et scénarios, hash d'état natif, replays signés ([e0d2c45](https://github.com/SforSkill/Project-s-server/commit/e0d2c450914f64fa3bda65e699404bd5002b4040))
* **training:** phase 4 console commands ([#19](https://github.com/SforSkill/Project-s-server/issues/19)) ([69686d9](https://github.com/SforSkill/Project-s-server/commit/69686d962f2febb7692674b65cb05dd884715448))

## [0.3.0](https://github.com/SforSkill/Project-s-server/compare/v0.2.1...v0.3.0) (2026-12-05)


### Features

* **training:** commandes setpos, setang, setstance et getpos ([#13](https://github.com/SforSkill/Project-s-server/issues/13)) ([db7a772](https://github.com/SforSkill/Project-s-server/commit/db7a772e630a1c64cbe94cdb8e954cc989089f31))

## [0.2.1](https://github.com/SforSkill/Project-s-server/compare/v0.2.0...v0.2.1) (2026-12-04)


### Bug Fixes

* **server:** ignorer les messages d'une connexion retirée dans le même lot ([289dbac](https://github.com/SforSkill/Project-s-server/commit/289dbac90d1f9bd7c508474ac31440b9ee944146))
* **server:** ignorer les messages d'une connexion retirée dans le même lot ([962d090](https://github.com/SforSkill/Project-s-server/commit/962d0906f591ae3798bbcc1f25efbd43d77d0177))

## [0.2.0](https://github.com/SforSkill/Project-s-server/compare/v0.2.0-alpha.3...v0.2.0) (2026-12-04)


### Bug Fixes

* **deps:** pin-project-lite retiré de crates.io (yanked) ([533a9c8](https://github.com/SforSkill/Project-s-server/commit/533a9c8c647f6b59d9b2cc67e695eb6d4d1f4208))
* **deps:** simulation v0.3.1 (calcul déterministe entre plateformes) ([6000258](https://github.com/SforSkill/Project-s-server/commit/6000258cbb3ae72da3282e394640b2833f2f3cb4))
* **deps:** simulation v0.3.1 (calcul déterministe entre plateformes) ([d518a8b](https://github.com/SforSkill/Project-s-server/commit/d518a8bc4cb02fde576175a96164a42068b9afee))

## [0.2.0-alpha.3](https://github.com/SforSkill/Project-s-server/compare/v0.2.0-alpha.2...v0.2.0-alpha.3) (2026-12-01)


### Features

* **server:** inspection d'arme diffusée aux autres joueurs ([#4](https://github.com/SforSkill/Project-s-server/issues/4)) ([c6fa07b](https://github.com/SforSkill/Project-s-server/commit/c6fa07bdc8d80dbc0f172283728258f3ea869b70))

## [0.2.0-alpha.2](https://github.com/SforSkill/Project-s-server/compare/v0.2.0-alpha.1...v0.2.0-alpha.2) (2026-11-28)


### Features

* **bots:** table [bot], préréglages et commandes de réglage ([467b8da](https://github.com/SforSkill/Project-s-server/commit/467b8da4f6edb4b0b270130276bc4089dfd939c6))

### Ajouté
- Table `[bot]` de `server.toml` (visée, intelligence tactique, jeu d'équipe, agressivité, variabilité de réaction, erreur humaine) et `--bot-preset easy|normal|hard|expert|smart|aimer`.
- Commandes `difficulty <0..1|préréglage>` (appliquée aux bots en jeu), `bot <clé> <0..1>` et `botinfo` (diagnostic réservé à l'hôte et à l'admin).

### Dépendances
- Project-s-simulation v0.2.0 (bots : `BotTuning`, `Sim::set_bot_tuning`, `Sim::bot_debug`) et Project-s-content v0.3.0.

## [0.2.0-alpha.1] - 2026-11-27

Premier tag de ce dépôt, extrait de `SforSkill/Projet-S` 0.1.0-alpha.1 (historique conservé). Comportement de jeu et format réseau inchangés.

### Modifié
- `game-server` → `ps-server`, `engine-visibility` → `ps-visibility` ; le binaire reste `projet-s-server` (unités systemd et images existantes inchangées).
- Le contenu vient de Project-s-content (`.content-version`) : `--data`, `PS_CONTENT_DIR` ou dépôt voisin.
- Release, image Docker et `compose.yaml` propres au serveur ; Helm et Agones passent dans Project-s-infra.
