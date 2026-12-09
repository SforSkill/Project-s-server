# Lien avec le Core (serveur officiel)

Avec `[core] url`, le serveur devient un serveur officiel. Un fil dédié, hors de la boucle de simulation, parle au Core. Contrats : `ps_core_protocol::heartbeat` (`ServerHeartbeat`, `HeartbeatReply`, `Allocation`, `PresenceReport`) et `ps_core_protocol::results::MatchResult`.

| Quand | Requête | Effet |
|---|---|---|
| toutes les 5 s | `POST /v1/server/heartbeat` | état (`ready`, `allocated`, `in_match`), version du serveur, protocole de jeu, version du contenu, joueurs, p99 du tick. La réponse dit si le serveur est compatible et quel match héberger. |
| départ ou retour d'un joueur de l'effectif | `POST /v1/server/player` | le Core garde le joueur sur son match et lui délivre un nouveau ticket à la reconnexion |
| fin du match | `POST /v1/server/result` | un seul résultat ; renvoyé tant que le Core n'a pas répondu (le Core déduplique sur `match_id`) |

Authentification : en-têtes `x-ps-server-id` et `Authorization: Bearer <secret>`. Le secret est donné une seule fois par `POST /v1/admin/servers` et lu dans `secret_file` (droits 0600), jamais dans `server.toml`.

## Match officiel

Dès qu'une allocation arrive :
- les clients présents qui ne sont pas de l'effectif sont exclus, la carte de l'allocation est chargée ;
- un joueur n'est accepté qu'avec un ticket pour ce `match_id`, au nom d'un compte de l'effectif et pour son équipe. Sans ticket valable au bout de 10 s, il est exclu ;
- chacun est placé dans le camp de son équipe : l'équipe qui commence en attaque est l'escouade 0, quels que soient les changements de camp ; changer d'équipe est refusé ;
- le serveur passe `in_match` au premier joueur vérifié ; le Core interrompt le match s'il n'a pas commencé avant `start_before` ;
- à la fin, le résultat porte tout l'effectif ; un joueur parti sans revenir est marqué `abandoned`. Le serveur reste sur le tableau des scores jusqu'à ce que le Core cesse d'envoyer l'allocation, puis revient à l'échauffement.

## Réseau

Le lien parle HTTP sans TLS : le Core et les serveurs doivent être sur un réseau privé (WireGuard, réseau `core` de l'infra). Une URL `https://` est refusée au chargement de la configuration. Si le Core est injoignable, le serveur continue : les comptes rendus attendent dans une file, le heartbeat reprend dès que le Core répond. Un serveur muet plus de 20 s est considéré perdu par le Core, qui libère les joueurs.
