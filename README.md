# PulsarFS

PulsarFS est un projet de système de fichiers bas niveau en Rust pour Linux.
L’objectif est de monter la même arborescence en lecture et en écriture sur
**exactement deux machines**, chacune équipée de son propre volume local.
Le projet est au stade de la conception.

## Deux machines, une seule arborescence

Les applications des deux machines pourraient écrire en même temps avec les
appels système habituels de Linux. PulsarFS intégrerait la réplication des
données et des métadonnées dans les deux sens (*write/write*). Les deux
machines devraient aussi coordonner leurs caches, leurs verrous et l’ordre
des opérations qui touchent les mêmes fichiers.

Imaginons que, sur chaque machine, un processus tente de créer le même fichier
de verrouillage avec [`O_CREAT | O_EXCL`](https://man7.org/linux/man-pages/man2/open.2.html).
Si le nom est libre, un seul doit réussir. L’autre doit recevoir `EEXIST`.
Si les deux obtiennent le verrou, ils risquent de lancer le même traitement
avant même que les machines aient pu comparer leurs volumes.

## Avis technique

L’intérêt du projet est de gérer ce type de conflit directement dans le
système de fichiers, là où le sens de chaque opération est connu.
Pour une première version, je privilégierais **la cohérence en cas de coupure**.
Si les machines perdent le contact, je suspendrais les écritures des deux
côtés jusqu’à la resynchronisation. Ce [compromis entre cohérence et disponibilité](https://groups.csail.mit.edu/tds/papers/Gilbert/Brewer6.pdf)
empêche les deux machines de valider des opérations incompatibles. En contrepartie,
la panne d’une seule machine bloque aussi les écritures sur l’autre.

Je proposerais aussi de confirmer [`fsync`](https://man7.org/linux/man-pages/man2/fsync.2.html)
uniquement lorsque les deux volumes ont enregistré durablement les modifications
du fichier. La latence du réseau pèserait alors sur chaque synchronisation.

La compatibilité avec toutes les charges de travail reste un objectif à vérifier.
Je commencerais par tester les créations concurrentes de petits fichiers, la
reprise d’une base de données après une panne et le débit sur de gros fichiers.
