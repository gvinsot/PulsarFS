# Créer un volume Docker avec PulsarFS

[Documentation](README.md) / [Projet](../README.md)

Sur une seule machine Linux, deux commandes suffisent depuis le dossier
du projet. Si le pilote `pulsarfs` fonctionne déjà, passez directement
à l’étape 2. Pour accéder au même volume depuis une autre machine,
suivez [la procédure sur B](#partager-le-volume-avec-une-seconde-machine).
Pour installer un cluster avec systemd, consultez le [guide Swarm](deployment.md).

> **Utilisez des données de test.** PulsarFS est expérimental. Les deux
> copies locales ne protègent pas contre la panne de la machine.

## 1. Démarrer PulsarFS

Il faut Docker Engine local démarré en mode root, sans remappage des
utilisateurs, un accès `sudo`, FUSE (`/dev/fuse`), Rust stable 1.89 ou plus
récent, Cargo et un compilateur C.

Si vous n’avez pas encore le projet, choisissez **Code → Download ZIP**
sur la [page du dépôt](../) et décompressez l’archive.
Ouvrez un terminal dans le dossier qui contient `Cargo.toml`.

```sh
sh scripts/docker-local.sh
```

Le [script](../scripts/docker-local.sh) compile PulsarFS, lance les deux
copies et démarre le pilote Docker. Attendez la ligne
`docker /run/docker/plugins/pulsarfs.sock on /srv/pulsarfs-local`.
Laissez ce terminal ouvert.

## 2. Créer le volume

Dans un deuxième terminal sur la même machine, choisissez un nom libre,
par exemple `pfs-demo`.

```sh
sudo docker volume create --driver pulsarfs pfs-demo
```

Docker affiche `pfs-demo`. Le volume est prêt. Par défaut, il accepte
64 Mio et seul l’utilisateur root du conteneur peut y écrire.
Pour une application qui utilise un autre compte, [précisez son UID et son GID
à la création](docker-swarm.md#deploy-the-example).

## Vérifier que les fichiers restent

Ce test facultatif utilise deux conteneurs BusyBox. Le premier écrit dans
le volume puis disparaît. Le second doit afficher **PulsarFS OK**.

```sh
volume=type=volume,source=pfs-demo,target=/data,volume-driver=pulsarfs,volume-nocopy
sudo docker run --rm --mount "$volume" busybox:1.37 sh -c 'echo "PulsarFS OK" >> /data/check' &&
sudo docker run --rm --mount "$volume" busybox:1.37 tail -n 1 /data/check
```

## Partager le volume avec une seconde machine

**Sur A**, laissez le script de l’étape 1 actif avec le volume créé à
l’étape 2. Pour vérifier le partage, exécutez le [test d’écriture](#vérifier-que-les-fichiers-restent)
ci-dessus sur A.

**Sur B**, utilisez la même version du projet et les mêmes prérequis que
sur A. Le client OpenSSH de B doit pouvoir se connecter au compte qui a
lancé PulsarFS sur A. Le serveur SSH sur A doit autoriser le transfert de
sockets Unix. **Réservez cet accès à une machine de confiance.** La sélection
des volumes limite les opérations du pilote Docker. Le montage et le socket
restent accessibles aux administrateurs de B et donnent accès à tous les
volumes de la machine A.

Dans le dossier du projet sur B, remplacez `alice@machine-a` par votre
destination SSH et `pfs-demo` par le nom du volume existant. Vous pouvez
d’abord [lister les volumes de A](#lister-les-volumes-et-vérifier-leur-identité).

```sh
sh scripts/docker-local.sh --connect alice@machine-a pfs-demo
```

Le script ouvre le tunnel SSH, vérifie le volume sur A et démarre le pilote
sur B. Il rattache le volume à Docker et affiche `PulsarFS ready: pfs-demo`.
**Gardez ce terminal ouvert.** Pour monter un volume de A sur B, utilisez
`--connect`. Sans argument, le script démarre un stockage indépendant.

Dans un autre terminal sur B, relisez le fichier écrit sur A.

```sh
sudo docker run --rm \
  --mount type=volume,source=pfs-demo,target=/data,volume-driver=pulsarfs,volume-nocopy,readonly \
  busybox:1.37 tail -n 1 /data/check
```

Vous devez voir **PulsarFS OK**. Vos applications peuvent lire et écrire
dans ce même volume sur les deux machines. Les deux copies restent sur A.
Si A ou la connexion SSH s’arrête, B perd l’accès aux fichiers.
Pour répartir les copies dès la création, consultez le
[guide de réplication sur deux machines](two-hosts.md).

### Lister les volumes et vérifier leur identité

Sur B, cette commande affiche les volumes de A puis ferme le tunnel SSH.
Elle fonctionne sans Docker, FUSE ni `sudo` sur B. Il faut le projet,
les outils de compilation et le même accès SSH que pour `--connect`.

```sh
sh scripts/docker-local.sh --list alice@machine-a
```

Sur A, utilisez `sh scripts/docker-local.sh --list` avec le compte qui a
démarré le stockage. Les deux commandes lisent le stockage de A sans
créer de volume. Chaque ligne donne le nom et le numéro d’inode du
répertoire, par exemple `pfs-demo=3`. Une liste vide signifie qu’aucun
volume Docker n’est disponible.

Pour retrouver le même volume après une coupure, conservez la ligne
obtenue et réutilisez-la sur B à chaque connexion. Remplacez `3` par le
numéro que vous avez vérifié sur A.

```sh
sh scripts/docker-local.sh --connect alice@machine-a pfs-demo=3
```

Si A a supprimé puis recréé le volume, la commande échoue avant de lancer
le pilote. Vérifiez le contenu sur A avant d’accepter le nouveau numéro.
Un numéro d’inode n’a de sens que sur le même stockage. Vérifiez aussi
la destination SSH, car deux stockages indépendants peuvent attribuer le
même numéro.

### Consulter les quotas

Si une écriture échoue par manque de place, vérifiez les deux limites du
volume, en octets et en inodes. Sur A, lancez la première commande. Sur B,
utilisez la seconde avec la destination SSH de A.

```sh
sh scripts/docker-local.sh --list --json
sh scripts/docker-local.sh --list --json alice@machine-a
```

Le résultat est un tableau JSON. Cet exemple montre un volume vide avec
les limites par défaut. Le répertoire lui-même compte pour un inode.

```json
[
  {
    "name": "pfs-demo",
    "ino": 3,
    "uid": 0,
    "gid": 0,
    "mode": "0700",
    "quota_root": 3,
    "shared_quota": false,
    "bytes": 0,
    "inodes": 1,
    "max_bytes": 67108864,
    "max_inodes": 4096
  }
]
```

Comparez `bytes` à `max_bytes` et `inodes` à `max_inodes`. Si
`shared_quota` vaut `true`, le volume partage les compteurs du répertoire
identifié par `quota_root`. Additionner les lignes qui ont le même
`quota_root` compterait plusieurs fois les mêmes données. Ces limites
portent sur les données logiques. Vérifiez aussi l’espace libre des disques.

Si Docker connaît déjà le volume et que le pilote fonctionne, vous pouvez
aussi lire ces compteurs dans le champ `Status` d’un seul volume.

```sh
sudo docker volume inspect --format '{{json .Status}}' pfs-demo
```

### Modifier les droits du volume

Si un conteneur reçoit « Permission denied », comparez son UID et son GID
aux champs `uid` et `gid` du [rapport JSON](#consulter-les-quotas).
`mode` indique les droits du répertoire en octal. Sur un ancien volume
sans propriétaire enregistré, les deux identifiants valent `null`.

**Le changement s’applique à tous les hôtes qui utilisent le volume.**
Il peut accorder ou retirer l’accès aux applications. Vérifiez la machine,
le nom et l’inode dans le rapport avant d’agir. Remplacez `pfs-demo=3`
par la valeur vérifiée et `1000:1001` par les identifiants numériques
de l’application. Avec `0750`, le propriétaire peut écrire et les membres
du groupe peuvent lire et parcourir le répertoire.

Sur A, utilisez le compte qui a démarré le stockage.

```sh
sh scripts/docker-local.sh --access pfs-demo=3 1000:1001 0750
sh scripts/docker-local.sh --list --json
```

Pour effectuer la même opération depuis B, ajoutez la destination SSH de A.

```sh
sh scripts/docker-local.sh --access pfs-demo=3 1000:1001 0750 alice@machine-a
sh scripts/docker-local.sh --list --json alice@machine-a
```

`--access` modifie ensemble le propriétaire, le groupe et le mode du
répertoire du volume. Les fichiers et sous-répertoires conservent leurs
propres droits. Les fichiers déjà ouverts restent ouverts. Si la connexion
se coupe, vérifiez `uid`, `gid` et `mode` pour le même inode avant de
réessayer. Le stockage a pu enregistrer les trois valeurs.

### Modifier les quotas

Vous pouvez changer les deux limites sans arrêter les conteneurs. Une
réduction peut empêcher les prochaines écritures. Vérifiez d’abord la
machine de stockage, [le nom et l’inode](#lister-les-volumes-et-vérifier-leur-identité)
ainsi que [les compteurs](#consulter-les-quotas). Seuls les volumes avec
`shared_quota` à `false` ont leurs propres limites.

Indiquez la taille en octets ou avec un suffixe `K`, `M`, `G` ou `T`
(puissances de 1 024), puis le nombre d’inodes. Les maxima sont de
1 Tio et 1 048 576 inodes. Pour passer à 128 Mio et 8 192 inodes,
remplacez `pfs-demo=3` par la ligne vérifiée. Sur A, exécutez ces
commandes avec le compte qui a démarré le stockage.

```sh
sh scripts/docker-local.sh --limit pfs-demo=3 128M 8192
sh scripts/docker-local.sh --list --json
```

Pour faire la même opération depuis B, ajoutez la destination SSH de A en
dernier argument. Le script ferme le tunnel à la fin de chaque commande.

```sh
sh scripts/docker-local.sh --limit pfs-demo=3 128M 8192 alice@machine-a
sh scripts/docker-local.sh --list --json alice@machine-a
```

En cas de succès, `--limit` reste silencieux après la compilation.
Dans le résultat de `--list --json`, vérifiez que `max_bytes` vaut
`134217728` et `max_inodes` vaut `8192`
pour le même inode. **Si la connexion se coupe, relisez ces valeurs avant
de réessayer.** Le stockage a pu enregistrer la modification.

Le nom seul, un inode différent ou des limites inférieures à l’usage
actuel provoquent un refus. Si votre application fixe `size` ou `inodes`
à la création, mettez ces options à jour avant le prochain déploiement.

### Rattacher plusieurs volumes avec un seul tunnel

Créez les volumes sur A. Par exemple, si `pfs-demo` et `photos` existent
déjà, lancez sur B la commande suivante à la place de celle à un seul volume.
Pour modifier une sélection en cours, arrêtez d’abord les conteneurs concernés
puis le script sur B.

```sh
sh scripts/docker-local.sh --connect alice@machine-a pfs-demo photos
```

Le script vérifie tous les noms avant de lancer le pilote. Attendez une
ligne `PulsarFS ready` par volume. Sur B, le pilote ne propose à Docker
que les volumes indiqués. Les conteneurs peuvent modifier leurs fichiers.
La création et la suppression de volumes se font sur A.

Si le script affiche `Cannot reach volume`, vérifiez le compte SSH, le nom
indiqué et le terminal sur A. Si Docker refuse l’un des volumes, le script
arrête le pilote et ferme le tunnel. Les noms déjà enregistrés dans Docker
sur B peuvent rester en place. Corrigez la cause et relancez la commande.

Vous pouvez combiner les deux formes, par exemple `pfs-demo=3 photos`.
Avec le nom seul, le script prend le volume présent au moment de la
connexion. Dans les deux cas, le pilote refuse tout remplacement pendant
la session.

## Arrêter et reprendre

Arrêtez les conteneurs qui utilisent le volume, puis appuyez sur **Ctrl+C**
dans le terminal du script sur B, puis sur A. Sur B, le script ferme aussi
le tunnel SSH. Conservez `~/.pulsarfs-local` et `/srv/pulsarfs-local.state`
sur A et `/srv/pulsarfs-client.state` sur B.

Pour reprendre, relancez l’étape 1 avec le même compte sur A, puis la
commande `--connect` sur B avant de redémarrer vos conteneurs. Après une
coupure SSH, arrêtez et relancez seulement le script de B si A fonctionne encore.
