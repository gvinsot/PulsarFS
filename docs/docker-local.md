# Créer un volume Docker avec PulsarFS

[Documentation](README.md) / [Projet](../README.md)

Sur une seule machine Linux, deux commandes suffisent depuis le dossier
du projet. Si le pilote `pulsarfs` fonctionne déjà, passez directement
à l’étape 2. Pour plusieurs machines, suivez le [guide Swarm](deployment.md).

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

## Arrêter et reprendre

Arrêtez les conteneurs qui utilisent le volume, puis appuyez sur **Ctrl+C**
dans le premier terminal. Le script conserve les données dans
`~/.pulsarfs-local` et le pilote garde son état dans `/srv/pulsarfs-local.state`.
Gardez ces dossiers sur la machine. Après un redémarrage, relancez uniquement
l’étape 1 avec le même compte avant de démarrer vos conteneurs.
