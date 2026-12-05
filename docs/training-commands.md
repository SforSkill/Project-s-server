# Commandes d'entraînement (`setpos`, `setang`, `setstance`, `getpos`)

Elles servent à rejouer un lineup : se placer à un point exact, avec un angle exact. Le client envoie la ligne de console dans `ClientMsg::Training` (protocole de jeu 2, `ps-sim-net::proto`). Le moteur, ses règles et le format des blocs sont dans `Project-s-simulation/docs/lineup-engine.md`.

| Commande | Effet |
|---|---|
| `setpos x y z` | pieds du joueur (bas du volume), unités du monde |
| `setang pitch yaw [0]` | visée en degrés ; le roulis doit valoir 0 |
| `setstance standing\|crouched` | posture |
| `getpos` | renvoie le bloc des trois commandes qui reproduit le placement actuel, au bit près |

## Règles appliquées par le serveur (`src/training.rs`, `Server::training_line`)

- **Slot** : la commande s'applique au joueur de la connexion, jamais à un slot fourni par le client (le message n'en porte pas).
- **Session** : seulement si le profil de règles est en mode `training`. Ailleurs : refus.
- **Simulation** : la simulation refuse aussi les bots, les joueurs morts, les valeurs non finies, les positions hors carte ou dans un mur.
- **Longueur** : au plus 256 octets (`TRAINING_LINE_MAX`), refus avant analyse.
- **Débit** : un seau de 8 commandes, rechargé à 4 par seconde, par connexion. Au-delà, la commande est ignorée sans réponse, pour ne rien amplifier.
- **Réponse** : une commande acceptée renvoie `ServerMsg::Placement` (placement normalisé : tangage borné à ±89°, lacet ramené dans l'intervalle). Le client recale sa prédiction et sa vue dessus. `getpos` répond par un `Notice`. Un refus répond par un `Notice` sans caractère de contrôle ni caractère de formatage invisible (inversion bidi, largeur nulle), tronqué à 120 caractères.
- **Replay** : l'entrée `SimInput::Teleport` est enregistrée seulement après un `apply` réussi, au tick où elle s'applique. Un refus n'est jamais enregistré. Le replay reproduit donc le match au hash près (test `training_commands_move_the_own_player_and_replay_exactly`).
- **Trace** : un journal `debug` (pas `info`, pour ne pas remplir les journaux de production) avec le slot et le tick, sans nom ni adresse.
- **Reconnexion** : le seau est rattaché à la connexion, donc une reconnexion repart d'un seau plein. C'est accepté : une reconnexion coûte une poignée de main complète, bien plus chère que 8 commandes.

Les commandes déjà envoyées par le client avant qu'il reçoive le `Placement` portent encore l'ancienne visée. Elles s'appliquent pendant un aller-retour réseau, puis les commandes suivantes portent les nouveaux angles, qui sont absolus.
