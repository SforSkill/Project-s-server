# Sessions d'entraînement : Replay & Retry et scénarios

Un serveur (en pratique le serveur local du client) peut démarrer sur une **session d'entraînement** au lieu d'un match. Ce n'est jamais un match :
- le replay de la session porte une origine (`Retry` ou `Scenario`), avec le SHA-256 du replay parent ;
- il n'a pas de document d'identité, donc il n'entre jamais dans la pool officielle ;
- une session est refusée sur un serveur à tickets du Core (`[core]` configuré).

## Replay & Retry

```
projet-s-server --retry match.psrp --retry-tick 23040 --retry-slot 2 [--retry-opponents reactive]
```

Le serveur recharge le replay (`ps_sim_net::branch::Timeline`) et se place **exactement** au tick demandé : même hash d'état profond que le match enregistré. Il applique ensuite la passation (`ps_sim_net::retry::prepare`). Le premier client qui rejoint prend l'emplacement repris et le contrôle du personnage, dans son état exact : position, vélocité, visée, santé, armure, inventaire, munitions, recul, flash, grenades en vol, timers du round.

Les autres humains enregistrés :
- `recorded` (par défaut) : ils rejouent leurs commandes enregistrées. Ce sont des trajectoires historiques, aveugles au changement (ghost replay) ;
- `reactive` : des bots les remplacent et réagissent.

Le replay de la session commence par les trames du parent jusqu'au tick de reprise, puis enregistre la suite. Il se relit seul (`play`).

## Relecture dans le jeu

```
projet-s-server --playback match.psrp [--playback-tick N]
```

Tous les joueurs enregistrés rejouent leur match. Les clients rejoignent en spectateurs (caméra libre du client). Pour reprendre la main à un instant, le client relance son serveur local en mode reprise sur le même fichier et au tick courant.

## Scénarios

```
projet-s-server --scenario exercice.json
```

Un scénario (`ps_sim_net::scenario::Scenario`, JSON v1) est produit par le Scenario Generator de Project-s-analytics à partir des erreurs réelles. Le serveur :
1. le valide contre les données du jeu ;
2. le met en place dans les règles `training` (positions, équipements, adversaires) ;
3. donne l'emplacement du joueur au premier client ;
4. applique les délais et les scripts des adversaires.

À la fin de la tentative (réussite, mort ou temps écoulé), il :
- annonce le résultat ;
- écrit `<replay>.attempt.json` ;
- ferme le replay.

## Signature des replays

`replay_signing_key = "/chemin/vers/replay.key"` (ou `--replay-signing-key`) : un fichier qui contient une graine Ed25519 de 32 octets en hexadécimal. Le serveur signe le SHA-256 de chaque replay dans le trailer du conteneur PSRP v2. La clé ne doit jamais entrer dans un dépôt.

## Tests

`crates/ps-server/src/server.rs` :
- `match_replays_hash_the_native_state_and_are_signed` ;
- `retry_session_gives_the_recorded_slot_to_the_joining_client` ;
- `playback_session_replays_the_match_to_spectators` ;
- `scenario_session_ends_with_an_attempt`.
