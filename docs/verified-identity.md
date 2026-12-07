# Identité vérifiée des joueurs

Un replay (`.psrp`) ne connaît que des slots et des pseudos. Un pseudo, ou toute autre information déclarée par le client, n'est **jamais** une identité.

## Fonctionnement

1. Le joueur obtient un ticket de connexion signé par le Core (aujourd'hui le site, après une connexion Steam). Le format est le contrat `ps_core_protocol::ticket::SignedTicket` de Project-s-protocol : Ed25519 sur `PS-TICKET-V1\0` suivi du JSON des claims.
2. Le client l'envoie une fois après `Welcome`, dans `ClientMsg::Authenticate` (Project-s-simulation). Un ancien serveur ignore ce message, et un ancien client n'en envoie pas : aucune rupture de protocole.
3. Le serveur vérifie la clé (`key_id` dans `[core].public_keys`), la signature, la version, le `server_id`, la fenêtre de validité (tolérance d'horloge de 5 s) puis applique la règle « un compte, une connexion, le ticket le plus récent gagne » (`issued_at`) :
   - un ticket plus ancien que le dernier vu pour ce compte est refusé (copie, ticket intercepté rejoué) ;
   - le même ticket présenté sur une deuxième connexion est refusé ;
   - un ticket plus récent (le Core en délivre un nouveau à chaque reconnexion, `POST /v1/match/ticket`) prend la place : l'ancienne connexion, souvent à demi ouverte après une coupure, est exclue (`Kicked`).

   La mémoire des tickets vus dure le temps du processus ; un ticket expire au bout de 10 minutes. Le client reçoit un `Notice` avec le résultat.
4. Le résultat est écrit à côté du replay, dans `<replay>.identity.json` :

```json
{
  "format": 1,
  "replay": "1796636479_ps_duel_lab_duel.psrp",
  "server_id": "…",
  "server_version": "0.3.0",
  "game_protocol": 2,
  "data_fingerprint": "d891b0beac3f9864",
  "started_unix": 1796636479,
  "closed_unix": 1796637800,
  "end_tick": 168000,
  "events": [
    { "kind": "join", "tick": 0, "slot": 0, "name": "Joueur", "bot": false },
    { "kind": "verified", "tick": 3, "slot": 0, "account_id": "…", "session_id": "…", "ticket_id": "…", "key_id": "site-2026-12", "ranked": false, "issued_at": 1765000000000 },
    { "kind": "rejected", "tick": 9, "slot": 1, "reason": "signature invalide" },
    { "kind": "leave", "tick": 5000, "slot": 0 }
  ]
}
```

Les événements sont rangés par tick. Un slot libéré puis repris par un autre joueur ne réutilise donc jamais l'identité du joueur précédent. Après un changement de carte, le nouveau replay reçoit de nouveau les comptes déjà vérifiés de chaque connexion. `closed_unix` indique que le replay a été fermé proprement (fin de match, changement de carte, arrêt) : la chaîne d'ingestion ne prend la paire qu'à partir de ce moment.

## Configuration

Voir la table `[core]` de `deploy/server.example.toml`. Sans `server_id` ni `public_keys`, aucun ticket n'est accepté : tous les joueurs restent non vérifiés.

## Coût

Une vérification Ed25519 par ticket reçu, et la réécriture d'un petit fichier à chaque arrivée, départ ou ticket. Aucun calcul n'est ajouté à chaque tick.
