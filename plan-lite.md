# Plan de développement de makedebpkg

Moteur Rust autonome de construction de paquets Debian. Le moteur et son plugin
Pacscript sont développés sur [makedebpkg](https://github.com/Xdavius/makedebpkg),
sur la branche `develop`. Le [dépôt de recettes](https://github.com/Xdavius/makedebpkg-recipes)
utilise aussi `develop` pour le travail en cours. Les recettes publiées
suivent la branche `main` du moteur. Les clients restent dans le fork Debstall
en veille.

Le [modèle de recette](https://github.com/Xdavius/makedebpkg-recipes/blob/main/sample.debscript)
donne les champs et valeurs possibles. Le [guide Debscript](docs/DEBSCRIPT.md)
décrit le contrat actuel et le [guide du moteur](docs/ENGINE.md) son fonctionnement.
Le [plan du client Rust](https://github.com/Xdavius/debstall/blob/main/apps/debstall-rs/plan-lite.md)
est conservé dans le fork.

## Champs de contrôle Makedebpkg

- `Makedebpkg-Recipe` reprend le `pkgname` de la recette pour toutes ses
  sorties, y compris les paquets construits séparément.
- `Makedebpkg-Type` et `Makedebpkg-From` reprennent les valeurs de `type`
  et `from` après application des surcharges propres au paquet. Pour AIC
  MCU1, les valeurs sont `dkms` et `git:branch:legacy-mcu1`. Chaque champ
  est émis si la valeur correspondante est déclarée.
- `Makedebpkg-Required-Repositories` est renseigné si `extradepends` pointe
  vers une recette de type `repository`. Par exemple, avec
  `extradepends = ["example-repo.debscript"]`, le moteur publie aussi le
  `.deb` de configuration `example-repo` lorsqu’on sélectionne le paquet
  qui en a besoin. L’activation du dépôt passe par l’installation de son
  paquet de configuration.
- Le [guide du moteur](docs/ENGINE.md) décrit le préfixe `XB-` utilisé dans
  `debian/control` pendant la construction.

## Principes

Garder le moteur autonome, avec Rust 2024 et les outils natifs de Debian.
Limiter les dépendances et conserver Rust 1.85 comme version minimale.
Maintenir le code et les commentaires en anglais et les diagnostics en anglais
et en français. Exécuter les phases des recettes dans le chroot et réutiliser
les acquisitions vérifiées selon leur TTL et la politique de rafraîchissement.
Respecter l’epoch Debian et les versions produites par le moteur, avec
`-makedebpkgREVISION` pour les paquets générés et `+makedebpkgREVISION` pour
les versions Debian reprises.

## État actuel

- **Sélection Git.** `git` suit le HEAD distant, `git:branch:<branche>` une
  branche, `git:release` la dernière release stable GitHub et `git:tag` le
  dernier tag versionné selon le tri Git, préversions incluses. Dans `from`,
  `git:tag:<tag>` sélectionne un nom exact et `git:commit:<id>` un commit
  complet. Une référence épinglée exige un `pkgver` fixe et le SHA-256 des
  sources. Les références mobiles acceptent `pkgver = "latest"`. Les anciens
  champs `branch`, `tag` et `release` restent lisibles. Les 13 recettes Git
  actives sont migrées. Heroic suit les releases stables et FreeTube les tags
  versionnés. Un artefact épinglé utilise son URL directe.
- **Artefacts et métadonnées.** Les types `binary`, `appimage` et `deb` acceptent
  des fichiers ou archives, des variantes par architecture et les artefacts
  de releases GitHub. Avec `type = "deb"`, `from = "apt"` suit les index HTTPS
  `Packages`, y compris les recettes regroupées comme Brave et son keyring.
  Les archives nommées, les variantes par sortie, les sommes distantes
  `remote:` et les dépendances sur les versions calculées sont utilisables.
  `rust-latest-bin` utilise Repology pour synchroniser ses six sorties.
- **URL HTTPS mobile.** `from = "url"` avec `pkgver = "latest"` suit une URL
  HTTPS unique sans variable de version ni requête Repology. La première
  acquisition repose sur HTTPS. Le moteur calcule le SHA-256 pour vérifier les
  réutilisations du cache. Discord lit la version du `.deb`. Pour une AppImage
  type 2, le moteur lit avec `unsquashfs` le champ `X-AppImage-Version` dans
  un fichier `.desktop` racine et échoue si ce champ manque.
- **Sources Debian.** `from` donne la suite source d’un paquet source nommé.
  Un `.dsc` local ou HTTPS est reconnu par son extension. Mesa prend ses sources
  dans sid et se construit pour Trixie avec Backports. Le moteur ordonne ses
  prérequis locaux libdrm, venus-protocol et wayland-protocols.
- **Construction et publication.** Le moteur utilise Rust et les outils natifs
  Debian, dont APT, dpkg, debhelper et mmdebstrap. Il crée un chroot par groupe
  compatible, construit sans privilèges et publie les résultats atomiquement.
  Makefile, CMake, Meson, Autoconf, Cargo, DKMS et l’installation directe de
  fichiers sont pris en charge. `pkgname`, `packages` et `package.optional`
  décrivent la recette et ses sorties. Les prérequis locaux peuvent sélectionner
  un binaire ou un groupe. Les règles de version Debian, l’epoch, les scripts de
  maintenance, le parallélisme et la coinstallabilité sont pris en charge.
- **Traducteur Pacscript.** Le plugin séparé `makedebpkg-pacscript` emploie le
  même moteur via un protocole JSON versionné. Il lit les métadonnées
  statiquement et exécute les phases dans le chroot Debian. Il couvre notamment
  les variantes Debian, les sources HTTPS ou locales, les sommes SHA-256 et
  SHA-512, les sous-modules et Git LFS. Le
  [guide du moteur et du plugin](README.md) détaille les limites du format.

## Validations

- Le 27 décembre 2026, `make check-all` exécuté hors ligne avec Rust 1.95
  et le plugin de test a donné 198 réussites et 30 tests ignorés sur le
  workspace. Les deux tests Python du dépôt de recettes passent.
- Les 28 recettes actives passent `--validate` et `--plan` pour Debian Trixie
  amd64. Les sélecteurs Git ont été vérifiés avec des dépôts locaux, dont un
  tag littéralement nommé `latest` et un commit épinglé.
- Les essais natifs antérieurs ont couvert de petits builds, les chroots partagés,
  les caches et interruptions, Lintian sur des paquets de dépôts, ainsi que
  libstrangle et MangoHud sur amd64 et i386. libstrangle a aussi été testé en
  coinstallation. Les six sorties Rust 1.100.1 ont été construites séparément
  sur amd64 et i386.
- [ ] Rejouer les builds en chroot sur un échantillon de recettes réelles après
  la migration Git. Vérifier les paquets du moteur et du plugin, les branches
  DKMS, FreeTube et Heroic. Rejouer la matrice sous Rust 1.85.1 et vérifier
  le moteur seul sans plugin.
- [ ] Valider la coinstallation et le rendu graphique de MangoHud. Revalider
  la publication multiarchitecture et l’installation des six paquets Rust
  après la correction des différences de documentation de `rust-src`.
- [ ] Auditer les licences et rechercher les dépendances de build masquées par
  les recettes précédentes dans un chroot partagé.

## Réutilisation des chroots avec OverlayFS

### Étape 1 — Séparer la session de build du bootstrap

- [x] Transmettre les entrées et les sorties du moteur à la session sous forme
  de chemins. Centraliser les hooks du parcours mmdebstrap dans la session et
  vérifier l’ordre de préparation, de build et d’export, ainsi que `TMPDIR`
  avec et sans `clean_build_on_disk`.
- [x] Rejouer le parcours natif sur Trixie pour disposer d’une référence de
  temps et d’écritures avec le cache APT chaud.

Référence du 29 décembre 2026 sur Trixie amd64 avec mmdebstrap 1.5.7.
Le moteur a construit un métapaquet local `overlay-baseline` après un build
d’amorçage. Les trois builds mesurés par mode ont réutilisé le même cache de
188 archives (138 Mio sur disque). APT a indiqué 0 octet à télécharger pour
les dépendances de build à chacun des six essais. Le nom, la version et
l’architecture du `.deb` publié ont été contrôlés à chaque essai.

| Mode                                       | Temps total médian | Blocs de sortie médians (`time %O`) |
| ------------------------------------------ | -----------------: | ----------------------------------: |
| Normal, `/tmp` sur tmpfs                   |            16,20 s |                             393 296 |
| `clean_build_on_disk`, `/var/tmp` sur ext4 |            22,13 s |                           3 073 504 |

Le temps inclut la création du chroot, le build et la publication. Le compteur
de sortie de GNU `time` couvre l’ensemble de la commande et de ses processus
enfants, y compris les exports du cache APT.

### Étape 2 — Créer et entretenir les bases réutilisables

- [x] Préparer avec `--prepare-bases` une base mmdebstrap par suite,
  architecture et politique Backports. Le cache système utilise un espace
  privé provisionné par utilisateur sous `/var/cache/makedebpkg/chroots/`.
  `--cache-dir` permet un emplacement accessible sans provisionnement système.
  Une base conserve les mappings UID/GID du bootstrap. Le cache des archives
  et le TTL des index APT restent indépendants de la durée de vie de la base.
- [x] Rafraîchir la base au premier accès après 24 h avec `apt-get update`
  puis `apt-get full-upgrade` sur une copie de préparation. Publier la nouvelle
  génération atomiquement sous verrou après réussite. Conserver la précédente
  en cas d’échec ou si une session la tient encore ouverte.
- [x] Lors d’une préparation, supprimer les bases inutilisées depuis 30 jours
  et les générations remplacées qui ne sont plus utilisées. Les tests couvrent
  l’expiration, la conservation en cas d’échec et les générations sous verrou.

Essai Trixie amd64 sans privilèges avec mmdebstrap 1.5.7. Le rafraîchissement
a pris 1,66 s sans paquet à mettre à niveau. Un bootstrap après expiration
avec un cache d’archives chaud a pris 10,59 s. Une génération maintenue
ouverte pendant le rafraîchissement est restée disponible jusqu’à la fin de
la session. Voir le [guide du cache](docs/ENGINE.md#persistent-debian-bases).

### Étape 3 — Monter OverlayFS et valider les replis

- [x] Monter la base dans un espace de montage privé. Créer `upperdir` et
  `workdir` dans `/tmp` en mode normal et dans `/var/tmp` en mode disque.
  Exécuter la même session de build sur la racine montée, puis démonter et
  supprimer les répertoires jetables. Noter le dernier montage réussi pour
  la purge et déclencher la préparation de la base au début du build.
- [x] Vérifier le répertoire d’écriture avec `statfs`. Signaler le chemin et
  la cause si le montage est impossible. En mode disque, le dossier de
  préparation des entrées peut aussi passer dans le cache si `/var/tmp` est
  inaccessible. Un `--cache-dir` explicite déplace le second emplacement vers
  `CACHE/tmp/UID/`.
- [x] Vérifier les cinq parcours sur Trixie amd64 sans privilèges, avec le
  cache de repli sur ext4. Une annulation nettoie la couche jetable et laisse
  la base réutilisable. Un échec de recette reste dans la session où il se
  produit. La préparation des bases protège les générations encore ouvertes.
  Le test natif des prérequis locaux et de la publication transactionnelle
  passe avec OverlayFS. Les replis mmdebstrap ont été validés avec l’UID 1000.

| Mode                  | Premier montage OverlayFS | Second montage OverlayFS         | Chroot mmdebstrap neuf            |
| --------------------- | ------------------------- | -------------------------------- | --------------------------------- |
| Normal                | `/tmp`                    |                                  | `/tmp` par défaut, selon `TMPDIR` |
| `clean_build_on_disk` | `/var/tmp`                | `/var/cache/makedebpkg/tmp/UID/` | `/var/tmp`                        |

Le métapaquet de référence a été reconstruit trois fois par mode avec le cache
APT chaud. Les temps et les blocs de sortie (`time %O`) sont des médianes.

| Mode               | Temps avant | Temps OverlayFS | Blocs avant | Blocs OverlayFS |
| ------------------ | ----------: | --------------: | ----------: | --------------: |
| Normal, `/tmp`     |     16,20 s |         11,29 s |     393 296 |         179 208 |
| Disque, `/var/tmp` |     22,13 s |         35,27 s |   3 073 504 |       2 147 968 |

En mode disque, les temps OverlayFS ont varié de 24,92 à 40,45 s sur ce
volume ext4. La copie isolée des archives APT dans la couche jetable a pris
0,23 s dans `/tmp` et 0,21 s dans `/var/tmp`. La comparaison avec les archives
déjà en cache a pris 0,29 s dans les deux cas, avec zéro bloc de sortie.

Un second essai a alterné les trois parcours sur le même ext4, avec le même
cache APT chaud et deux builds par parcours. Le chroot neuf a pris 23,70 et
36,01 s. OverlayFS standard a pris 25,28 et 24,87 s, dont environ 17 s entre
le début de l’installation APT et `dpkg-buildpackage`. Avec `volatile`, les
deux builds ont pris 11,88 s, dont environ 5,3 s pour cette phase.

Le mode disque essaie `volatile` pour la couche jetable et retente le montage
standard au même emplacement si l’option est refusée. La base, les caches et
la publication restent hors du montage volatile. Le mode normal garde le
montage standard. [Synchronisation OverlayFS](https://docs.kernel.org/filesystems/overlayfs.html#volatile-mount)

## Rétention des archives APT

- [x] Consigner les `.deb` sélectionnés pour installation par APT ou installés
  au bootstrap mmdebstrap. Donner 30 jours de grâce aux archives déjà présentes.
- [x] Évincer les archives inutilisées depuis 30 jours et appliquer un plafond
  global de 5 Gio configurable avec `apt_cache_max_gib`. Évincer les moins
  récemment utilisées en premier et respecter les verrous des profils actifs.
  Les index APT et les bases Debian conservent leurs propres règles.

## Sources, suite cible et versions

1. **Suite source.** La syntaxe `source = "mesa"` et `from = "sid"` reste en place.
   Étudier `debian:sid` pour une source nommée, `local` pour les entrées locales
   et l’intérêt éventuel de `type = "dsc"`. Définir comment exprimer une version
   source Debian complète avec son epoch et sa révision. La note précédente
   proposait `source_version`. Comparer cette piste avec le rôle de `pkgver`.
   Chercher une version exacte dans les index `Sources` signés, puis dans Debian
   Snapshot si les miroirs l’ont retirée. Vérifier le `.dsc` et ses composants
   avant extraction. Snapshot permet de retrouver les fichiers et un index
   signé de la suite établit leur appartenance à cette suite.
2. **Suite cible.** Appliquer la priorité retenue `--suite` → `target` de la
   recette → configuration → suite de l’hôte. Aujourd’hui, un désaccord entre
   `--suite` et `target` produit une erreur. Retirer ce conflit et les `target`
   redondants. Conserver `arch` et `repository.targets`, avec vérification des
   variantes et des prérequis dans la cible résolue.
3. **Repology.** Étudier son déplacement vers la CI pour maintenir des versions
   fixes. Tester le manifeste officiel `channel-rust-stable.toml` pour résoudre
   ensemble les archives de `rust-latest-bin` et leurs empreintes.
4. **Résolution, acquisition et persistance.** Un `.debscript` local doit
   fonctionner seul. La résolution doit être utilisable sans écrire de
   lockfile, télécharger deux fois le même fichier ou recalculer une empreinte
   déjà vérifiée. Étudier `--resolve`, `--lock` et `--locked`. Le moteur lirait
   ou générerait un verrou à la demande. La CI pourrait maintenir les verrous
   et le catalogue, que le futur wrapper pourrait consulter.
5. **Retraits rapides.** Distinguer fraîcheur des métadonnées et présence des
   fichiers en cache. Prévoir une résolution dynamique à la demande si une URL
   versionnée disparaît entre deux passages de la CI. Une divergence avec une
   empreinte verrouillée doit être signalée. La syntaxe du mode dynamique,
   la portée du lockfile et la politique de repli restent à définir.

### Cas à conserver pour les essais

- **Discord** illustre un `.deb` à URL mobile sans empreinte publiée.
- **Epic Games Launcher Linux** fournit des `.deb` et des AppImages. Dans la
  preview AppImage examinée, `X-AppImage-Version` était absent. La version
  figurait dans la redirection et le manifeste CycloneDX. Chercher une règle
  générique avant de créer une recette.
- **Tachyfy** illustre les URL versionnées susceptibles de disparaître. Les
  [manifestes amd64](https://tachyfy.app/updates/latest-linux.yml) et
  [arm64](https://tachyfy.app/updates/latest-linux-arm64.yml) fournissent
  version, URL et SHA-512 pour DEB et AppImage. Le `.deb` amd64 et l’AppImage
  arm64 de la version 1.0.44 ont été vérifiés pendant la session précédente.
  Les recettes Epic et Tachyfy restent à écrire si ces cas sont retenus.

## Interface avec la CI et le client

- [ ] Fournir les métadonnées de recette et de résolution nécessaires à la CI
  du dépôt de recettes. Le schéma du catalogue et ses usages sont suivis dans
  le [plan du client](https://github.com/Xdavius/debstall/blob/main/apps/debstall-rs/plan-lite.md#1-catalogue-et-sélection).

## Autres travaux du moteur

- [x] Produire plusieurs paquets avec une même recette DKMS, à partir
  d’une seule arborescence Git. Configurer les modules, fichiers et conflits
  par sortie.
- [x] Autoriser les surcharges de construction dans les paquets d’une recette.
  AIC8800D80 hérite de la source, du type et de la politique de version,
  puis surcharge la branche du paquet MCU1. Chaque paquet suit sa version.
  Brave hérite de l’index APT stable pour le navigateur stable et le keyring.

- [ ] Compiler depuis des archives sources et réutiliser un dossier `debian/`
  amont dans un dépôt Git. Préserver les règles et scripts Debian, puis appliquer
  les adaptations du moteur. Utiliser Lutris comme cas Meson et Python.
- [ ] Étendre Debhelper aux projets Python (`pybuild` et `dh_python3`), aux
  systèmes supplémentaires (qmake, Ant, Perl, Ninja) et, selon les besoins,
  à un parcours avec phases déclarées. Étudier `type = "auto"` pour DKMS et
  `buildsystem = "auto"` pour les archives. Traiter les détections ambiguës.
- [ ] Étendre la politique systemd aux sources Debian et aux unités utilisateur.
  Tester tmpfiles et sysusers. Définir les niveaux de compatibilité Debhelper
  au-delà de 13, les profils et les restrictions d’architecture.
- [ ] Étudier le renommage d’un `.deb` reconditionné, en couvrant l’identité du
  paquet, les relations, les scripts de maintenance et la migration APT.
- [ ] Préciser l’isolation hors réseau et l’éviction physique des caches.
  Évaluer SHA-512, sous-modules, LFS, caches Cargo, autres hébergeurs de releases,
  signatures de tags et options de nettoyage ou de désactivation des tests.
- [ ] Étudier `--analyse-source URL` pour générer un modèle éditable à partir
  d’une URL Git, d’une release ou d’un artefact. Préremplir les champs fiables et
  laisser les autres à compléter. Voir les [cas de référence](docs/SOURCE-ANALYSIS.md).

## Historique

Les journaux d’essais et les recherches détaillées sur Snapshot, NVIDIA et
VSCodium restent accessibles dans Git. Depuis le dépôt `client`, consulter
`git show 3465bb4:apps/makedebpkg/plan-backend.md` ou
`git show 3465bb4:apps/makedebpkg/plan-debian-source-versions.md`.
