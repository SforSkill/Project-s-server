# Changelog

Toutes les versions de `Project-s-server`. Format : [Keep a Changelog](https://keepachangelog.com/fr/1.1.0/), versions [SemVer](https://semver.org/lang/fr/).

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
