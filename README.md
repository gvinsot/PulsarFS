# PulsarFS

PulsarFS est un prototype de système de fichiers en Rust pour Linux.
**Deux machines peuvent lire et modifier la même arborescence** via l’interface
bas niveau de [FUSE](https://docs.rs/fuser/0.23.0/fuser/trait.Filesystem.html).
Chaque machine conserve un journal des données et des métadonnées sur son disque.

> **Version expérimentale.** Utiliser des données de test. La perte d’un nœud
> interrompt les lectures et les écritures. Les limites actuelles sont de
> 64 Mio de données logiques et 4 096 inodes par volume, racine comprise.

## Deux machines, une seule arborescence

Les deux montages acceptent des écritures (*write/write*). Un coordinateur
fixe sur A ordonne toutes les opérations. Si deux processus tentent de créer
le même nom libre avec [`O_CREAT | O_EXCL`](https://man7.org/linux/man-pages/man2/open.2.html),
une seule création réussit et l’autre reçoit `EEXIST`. Pour `O_APPEND`, A choisit
la position à la fin du fichier au moment de traiter chaque requête.

```text
Machine A                                 Machine B
Montage FUSE A                            Montage FUSE B
      │                                         │
      ▼                                         │
Coordinateur A ◄──────── requêtes ───────────────┘
      │
      ├── journal A ──── opérations ────► réplique B ── journal B
      └──────────────── confirmation ◄─────────┘
```

Le montage permet de créer, lister, renommer et supprimer fichiers et
répertoires, de lire, écrire, tronquer et synchroniser les fichiers, et de
modifier leurs permissions. Les lectures passent par A. Les données utilisent
les entrées-sorties directes de FUSE et les attributs ont une durée de cache nulle.

## Essai local

Prévoir Linux, Rust stable (au moins 1.89), Cargo et un compilateur C.
Le montage demande aussi `/dev/fuse` et, pour un utilisateur ordinaire,
`fusermount3`. Les tests Cargo et la ligne de commande fonctionnent sans FUSE.

```sh
cargo build --locked --release
export PATH="$PWD/target/release:$PATH"
lab=$(mktemp -d)
mkdir "$lab/montage-a" "$lab/montage-b"
pulsarfs replica "$lab/b" essai &
replica=$!
pulsarfs primary "$lab/a" essai "$lab/b/replica.sock" &
primary=$!
```

Attendre les messages de démarrage des deux services. Ils créent eux-mêmes les
répertoires privés des volumes. Pour les rouvrir, reprendre les mêmes chemins,
identifiant de paire et rôles.

```sh
api="$lab/a/api.sock"
pulsarfs create "$api" /note
pulsarfs write "$api" /note 0 Bonjour
pulsarfs cat "$api" /note
pulsarfs sync "$api"
pulsarfs --help
```

Pour essayer les appels système habituels, monter deux fois l’arborescence.

```sh
pulsarfs mount "$api" "$lab/montage-a" &
pulsarfs mount "$api" "$lab/montage-b" &
```

Une fois les deux montages actifs, écrire dans B et lire depuis A.

```sh
mountpoint "$lab/montage-a" && mountpoint "$lab/montage-b" &&
    printf ' à tous\n' >> "$lab/montage-b/note" &&
    cat "$lab/montage-a/note"
```

Le résultat attendu est `Bonjour à tous`. Démonter les deux vues avant
d’arrêter les services. Les volumes restent dans `$lab`.

```sh
fusermount3 -u "$lab/montage-a"
fusermount3 -u "$lab/montage-b"
kill "$primary" "$replica"
```

## Déploiement sur deux hôtes de test

Utiliser le même binaire sur les deux hôtes. L’exemple suppose un compte
`alice` sur chacun et un accès SSH de A à B. Adapter les chemins absolus.
Sur **chaque machine**, préparer un dossier privé et un point de montage vide.

```sh
mkdir -m 700 /home/alice/pfs /home/alice/vue
```

Sur **B**, démarrer la réplique au premier plan.

```sh
pulsarfs replica /home/alice/pfs/volume essai
```

Sur **A**, démarrer le coordinateur puis garder le tunnel ouvert.
Les deux [redirections de sockets Unix d’OpenSSH](https://man.openbsd.org/ssh)
transportent respectivement la réplication de A vers B et les appels de B vers A.

```sh
pulsarfs primary /home/alice/pfs/volume essai /home/alice/pfs/pair.sock &
ssh -N -o ExitOnForwardFailure=yes \
  -L /home/alice/pfs/pair.sock:/home/alice/pfs/volume/replica.sock \
  -R /home/alice/pfs/api.sock:/home/alice/pfs/volume/api.sock alice@machine-b
```

Dans un autre terminal sur chaque hôte, lancer la commande correspondante.

```sh
# Sur A
pulsarfs mount /home/alice/pfs/volume/api.sock /home/alice/vue
# Sur B
pulsarfs mount /home/alice/pfs/api.sock /home/alice/vue
```

Créer un fichier dans la vue de A, ajouter du texte depuis B, puis le relire
sur A. Pour arrêter, exécuter `fusermount3 -u /home/alice/vue` sur chaque hôte
avant de fermer SSH et les services. En cas de redémarrage du tunnel, vérifier
que ses anciens sockets de redirection sont bien libérés.

## Persistance et reprise

1. A vérifie que le journal de B correspond à un préfixe du sien. Chaque
   enregistrement contient une empreinte BLAKE3 qui dépend du précédent et
   de l’opération. L’identifiant de paire détermine l’empreinte initiale.
2. A rattrape le retard éventuel de B puis traite la requête. Chaque modification
   est écrite dans un fichier temporaire, synchronisée, publiée sous son numéro
   de séquence et suivie d’une synchronisation du répertoire, sur A puis sur B.
3. A renvoie le succès après confirmation du même numéro et de la même empreinte
   par B. Chaque écriture réussie a déjà franchi ces étapes quand l’application
   appelle [`fsync`](https://man7.org/linux/man-pages/man2/fsync.2.html).

**En cas de coupure**, les opérations qui ne peuvent joindre la paire échouent
avec `EIO`. Aucun nœud ne se promeut seul. Si A a publié une opération juste
avant la coupure, celle-ci peut devenir visible à la reprise malgré une erreur
côté client. Vérifier le résultat avant de réessayer un ajout. Une fois la
connexion rétablie, `pulsarfs sync` ou la requête suivante relance le rattrapage.

Au démarrage, chaque service rejoue son journal et refuse un enregistrement
invalide ou une séquence trouée. Si B est en avance ou si les historiques
divergent, A refuse la reprise automatique. Préserver les deux volumes pour
diagnostic. Ne jamais modifier les fichiers du journal pendant le fonctionnement.

## Tests

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
sh tests/fuse.sh target/release/pulsarfs
```

Les tests Rust couvrent notamment les accès concurrents, la perte d’une
confirmation, le redémarrage des deux processus, la corruption et le rattrapage
de B. Le dernier test exige FUSE et utilise deux montages temporaires.

## Limites et plan de développement

Cette version privilégie la [cohérence pendant les coupures](https://groups.csail.mit.edu/tds/papers/Gilbert/Brewer6.pdf).
Le coût de cette simplicité est un aller-retour vers B même pour une lecture,
avec une seule opération en cours. Les priorités suivantes sont proposées.

1. **Stockage.** Remplacer l’arbre intégralement en mémoire par des blocs et
   compacter le journal. Aujourd’hui, chaque opération ajoute un fichier sur
   disque. Les inodes supprimés restent accessibles aux descripteurs ouverts
   et continuent de compter dans les quotas, même après redémarrage.
2. **Compatibilité Linux.** Ajouter les verrous distribués, les liens et la gestion
   multi-utilisateur. Les demandes de verrous `flock` et `fcntl` sont refusées.
   Seule la date de modification est conservée. Le montage est réservé à son
   propriétaire. L’accès aux sockets donne le contrôle du volume.
3. **Validation des usages.** Mesurer la latence de `fsync`, le débit sur gros
   fichiers et la reprise après panne avec des applications réelles. La compatibilité
   avec les bases de données, les machines virtuelles et l’ensemble de POSIX
   reste à établir.
