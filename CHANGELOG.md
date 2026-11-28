# Changelog

Toutes les versions de `Project-s-server`. Format : [Keep a Changelog](https://keepachangelog.com/fr/1.1.0/), versions [SemVer](https://semver.org/lang/fr/).

## [0.2.0-alpha.2](https://github.com/SforSkill/Project-s-server/compare/v0.2.0-alpha.1...v0.2.0-alpha.2) (2026-11-28)


### Features

* **bots:** table [bot], préréglages et commandes de réglage ([467b8da](https://github.com/SforSkill/Project-s-server/commit/467b8da4f6edb4b0b270130276bc4089dfd939c6))

## [Non publié]

### Ajouté
- Table `[bot]` de `server.toml` (visée, intelligence tactique, jeu d'équipe, agressivité, variabilité de réaction, erreur humaine) et `--bot-preset easy|normal|hard|expert|smart|aimer`.
- Commandes `difficulty <0..1|préréglage>` (appliquée aux bots en jeu), `bot <clé> <0..1>` et `botinfo` (diagnostic réservé à l'hôte et à l'admin).

### Dépendances
- Project-s-simulation épinglée sur le commit `809ecac` (bots : `BotTuning`, `Sim::set_bot_tuning`, `Sim::bot_debug`) en attendant sa prochaine version publiée ; revenir à un tag dès sa sortie.

## [0.2.0-alpha.1] - 2026-11-27

Premier tag de ce dépôt, extrait de `SforSkill/Projet-S` 0.1.0-alpha.1 (historique conservé). Comportement de jeu et format réseau inchangés.

### Modifié
- `game-server` → `ps-server`, `engine-visibility` → `ps-visibility` ; le binaire reste `projet-s-server` (unités systemd et images existantes inchangées).
- Le contenu vient de Project-s-content (`.content-version`) : `--data`, `PS_CONTENT_DIR` ou dépôt voisin.
- Release, image Docker et `compose.yaml` propres au serveur ; Helm et Agones passent dans Project-s-infra.
