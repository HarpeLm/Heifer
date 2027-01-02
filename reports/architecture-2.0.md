# Architecture 2.0 de heifer

Mis à jour le 2 janvier 2027, après la sortie de la 1.13.0 et une comparaison avec le code de `main`.

Les codecs ne posent pas de problème : ils sont déjà purs, sans C ni `unsafe`. Ce qui alourdit les builds, c’est **la façade monolithique et des features qui tirent des codecs non demandés**. La 2.0 doit donner à chaque projet exactement les codecs qu’il choisit, avec une API publique stable.

## 0. Décisions

| Sujet | Décision | Statut |
|---|---|---|
| Codecs par défaut | `default = []`, aucune feature `full`/`all` | validé |
| Chaque codec à part | AVIF, HEIC, WebP, PNG, TIFF, JPEG et les futurs codecs : chacun a une feature de lecture et une d’écriture, et n’active aucun autre codec | validé |
| `to_rgba8()` | marche toujours ; seuls ICC, primaires et gamuts demandent `color` | validé |
| Brotli | pas en 2.0, ajouté ensuite avec `heifer-brotli` | validé |
| Crate principal | `heifer` reste le crate principal, le seul que les projets installent | validé |
| HEIF | un dossier `heif/` dans `heifer`, derrière une feature ; pas de crate `heifer-heif`, `heifer-heic` ni `heifer-avif` | retenu |
| Couleur, métadonnées, HDR | des modules de `heifer` sous feature, pas des crates | validé |
| Crates HEVC et AV1 | utilisables seuls, sauf les modules partagés avec les encodeurs | validé |
| `heifer-hevc-common` | pas fait : trop peu de gain | validé |
| `heifer-cli` | garde `image` et `png` | validé |
| Choix du codec | `match` avec `cfg`, pas de table `dyn` ni de crate `heifer-codec-api` | retenu |
| Lecture | un fichier ouvert (`open`) remplace `FormatAdapter` | retenu, à confirmer par un prototype |
| Pixels | quelques représentations seulement (section 4.1) | proposé |
| Options d’encodage | le codec est toujours donné, pas de HEVC implicite (section 4.8) | proposé |
| Crates de format | PNG, JPEG, TIFF, etc. restent utilisables seuls (section 8) | proposé |

Ce document remplace la partie « visé pour la 2.0 » de `plan-standard-crates-io.md`, qui proposait `default = ["heic", "avif"]` et une feature `full`.

## 1. Ce qui bloque aujourd’hui

| Problème | Preuve / conséquence |
|---|---|
| **Les encodeurs imposent HEVC** | `avif-encoder`, `webp-encoder`, `tiff-encoder` et `png-encoder` activent `encoder`, donc `heic` et les deux crates HEVC. `heifer-js/avif` embarque ainsi HEVC pour rien. |
| **Défauts trop lourds** | `default = ["heic", "encoder", "avif", "unci-compression"]` compile l’encodeur HEVC, le décodeur AV1 et Brotli pour quelqu’un qui veut juste lire un HEIC. `jpeg` en est sorti avec la 1.13. |
| **Dépendances externes inutiles** | `unci-compression` tire `miniz_oxide`, `brotli-decompressor`, `adler2`, `alloc-no-stdlib`, `alloc-stdlib`, alors que `heifer-deflate` existe déjà, sans dépendance. |
| **Encodeurs dépendants des décodeurs** | `heifer-hevc-enc` dépend de `heifer-hevc-dec` (27,8 k lignes), `heifer-av1-enc` de `heifer-av1-dec` (28,9 k), `heifer-webp-enc` de `heifer-webp-dec` (6,6 k). |
| **Dépendances croisées entre formats** | `heifer-tiff` dépend toujours de `heifer-jpeg`, `heifer-webp-dec` et `heifer-deflate`, même pour un TIFF non compressé. |
| **Décodeur et encodeur non séparés** | `heifer-png`, `heifer-jpeg` et `heifer-tiff` compilent toujours les deux. |
| **Façade monolithique** | `crates/heifer` fait 25,9 k lignes : `heif.rs` 5 k, `icc.rs` 3,4 k, `encode.rs` 2,3 k, `color.rs` 1,9 k, `reader.rs` et `sequence.rs` 1,7 k chacun. Les `cfg(feature)` y sont éparpillés. |
| **Types HEVC utilisés comme types communs** | Sans `heic`, `no_hevc.rs` doit recopier les types d’image de `heifer-hevc-dec` pour AV1 et `unci`. |

### Tailles mesurées (1.13.0)

Petits programmes sur macOS arm64, `opt-level = 3`, LTO, `codegen-units = 1`, `panic = "abort"`, symboles retirés :

| Build | Binaire |
|---|---:|
| programme Rust sans heifer | 0,30 Mo |
| heifer sans codec | 0,55 Mo |
| décodage `webp` | 0,77 Mo |
| décodage `png` | 0,80 Mo |
| décodage `tiff` | 1,03 Mo |
| décodage `heic` (avec ou sans `jpeg`) | 1,94 Mo |
| décodage `avif` | 2,73 Mo |
| décodage `heic` + `avif` | 4,12 Mo |
| décodage de tous les formats | 4,85 Mo |
| encodage HEIC | 1,81 Mo |
| encodage AVIF, 1.13.0 | 2,95 Mo |
| **encodage AVIF, HEVC retiré** | **1,51 Mo** |

Module wasm de `heifer-js/avif`, avant `wasm-opt` :

| Build | Brut | gzip |
|---|---:|---:|
| 1.13.0 | 3,89 Mo | 1,17 Mo |
| **HEVC retiré** | **1,59 Mo** | **0,51 Mo** |

« HEVC retiré » est une copie de la 1.13.0 où les quatre features d’encodage n’activent plus `encoder`. Seul `Cargo.toml` change, et les tests de `heifer` passent pour chacun des quatre encodeurs. C’est le changement `eb630ca9`, annulé pour la 1.13 (`a879d8ff`) car il casse le semver.

`heic` et `heic` + `jpeg` ont la même taille parce que le programme ne lit pas de miniature : le code JPEG jamais appelé est retiré. L’architecture doit garder cette propriété (section 5).

### À garder

- `heifer-core` et `heifer-deflate` : aucune dépendance ;
- `heifer-isobmff` : déjà indépendant des codecs ;
- la lecture partielle de `reader.rs`, le décodage image par image de `sequence.rs` et le cache de tuiles de `viewer.rs` ;
- `heifer_tiff::Decoder`, qui est déjà un fichier ouvert (`new`, `info`, `decode(region)`, `set_page`) ;
- les algorithmes des codecs : **on ne les réécrit pas**, on change seulement les frontières entre crates.

## 2. Architecture cible

Deux règles : **un format dépend de ses codecs, jamais l’inverse**, et **aucun crate interne ne dépend de `heifer`**.

```text
heifer                      crate principal : API publique, détection du format, erreurs, features
│   src/heif/               la boîte HEIF : items, grilles, alpha, séquences, lecture partielle, unci
│   │   hevc.rs  av1.rs  jpeg.rs  unci.rs      un fichier par codec, chacun sous sa feature
│   src/color/              ICC, primaires, gamuts     (feature color)
│   src/metadata/           EXIF, XMP, IPTC typés      (feature metadata)
│   src/hdr/                PQ/HLG, gain maps          (feature hdr)
│   src/webp.rs  png.rs  tiff.rs  jpeg.rs
│
├── heifer-core             Image, limites, contrôle, YCbCr ↔ RGB de base
├── heifer-isobmff          boîtes ISOBMFF, aucun codec (HEIC et AVIF seulement)
├── heifer-hevc-dec         lecture HEIC
├── heifer-hevc-enc         écriture HEIC
├── heifer-av1-dec          lecture AVIF
├── heifer-av1-enc          écriture AVIF
├── heifer-webp-dec         lecture WebP
├── heifer-webp-enc         écriture WebP
├── heifer-png              features decode / encode
├── heifer-jpeg             features decode / encode
├── heifer-tiff             features decode / encode, compressions au choix
└── heifer-deflate          pour PNG, et au choix pour TIFF et unci

partagés entre décodeur et encodeur :
heifer-webp-common, heifer-av1-common

en aval de heifer :
heifer-image (crate `image`), heifer-cli, npm/ (heifer-js)

après la 2.0 :
heifer-brotli
```

Cela fait 17 crates, contre 14 aujourd’hui : seuls `heifer-webp-common`, `heifer-av1-common` et `heifer-image` s’ajoutent.

### Pourquoi un seul dossier HEIF

HEIF est le format de fichier (la boîte), HEVC et AV1 sont les codecs rangés dedans : HEIC = HEIF + HEVC, AVIF = HEIF + AV1. Une boîte unique ne veut pas dire un codec unique : chaque codec est une dépendance optionnelle. Avec `features = ["avif"]`, aucun crate HEVC n’est compilé, et avec `features = ["png"]`, le dossier `heif/` ne l’est pas non plus.

Un crate séparé n’apporterait rien à l’utilisateur et ferait un crate de plus à publier. Il pourra toujours être extrait plus tard sans changer l’API.

Deux lecteurs séparés, un pour HEIC et un pour AVIF, géreraient mal les fichiers réels :

- un HEIC de Fujifilm a une image `hvc1` et une miniature `jpeg` ;
- un HEIC ou un AVIF peut contenir un item `unci` ;
- les marques `mif1` et `miaf` ne disent pas le codec : il faut lire `meta`, puis décider item par item.

Un build AVIF seul garde le petit lecteur de la boîte `hvcC` de `heifer-isobmff`. Il lit un en-tête et ne contient aucun code de codec.

### Autres points

- **`heifer` a ses propres types d’image natifs** (plans YCbCr), et `heif/hevc.rs` y convertit ceux du décodeur sans copier les pixels. Cela supprime `no_hevc.rs`. Les types de `heifer-hevc-dec` ne peuvent pas partir tels quels dans `heifer-core` : ils ont des méthodes publiques qui prennent un `Sps`, donc les déplacer casserait l’API publiée de ce crate.
- **`default = []` ne tire que `heifer-core`** : ni conteneur, ni codec.
- **Tous les codecs sont dans le workspace.** Ni `libheif`, ni `dav1d`, ni `zune-*`, ni `miniz_oxide`, ni `brotli-decompressor`. Seule exception : `heifer-cli` garde `image` et `png`, qui ne touchent pas la bibliothèque.
- **`heifer-tiff` garde un petit besoin commun** : ses modules LZMA et Zstandard utilisent `heifer_deflate::copy`. Avant de rendre `heifer-deflate` optionnel, il faut déplacer cette fonction dans `heifer-core`.

## 3. Features de la 2.0

```toml
[features]
default = []

# Lecture
heic = ["_heif", "dep:heifer-hevc-dec"]
avif = ["_heif", "dep:heifer-av1-dec"]
webp = ["dep:heifer-webp-dec"]
png  = ["dep:heifer-png", "heifer-png/decode"]
tiff = ["dep:heifer-tiff", "heifer-tiff/decode"]
jpeg = ["dep:heifer-jpeg", "heifer-jpeg/decode"]   # et les miniatures JPEG des HEIC

# Écriture : n'active ni un autre codec, ni la lecture du même format
heic-encoder = ["_heif", "dep:heifer-hevc-enc"]    # remplace `encoder`
avif-encoder = ["_heif", "dep:heifer-av1-enc"]
webp-encoder = ["dep:heifer-webp-enc"]
png-encoder  = ["dep:heifer-png", "heifer-png/encode"]
tiff-encoder = ["dep:heifer-tiff", "heifer-tiff/encode"]
jpeg-encoder = ["dep:heifer-jpeg", "heifer-jpeg/encode"]

# Compressions au choix
tiff-deflate = ["heifer-tiff?/deflate"]
tiff-jpeg    = ["heifer-tiff?/jpeg"]
tiff-webp    = ["heifer-tiff?/webp"]
unci-compression = ["dep:heifer-deflate"]

# Modules au choix
color    = []
metadata = []
hdr      = ["color"]

# Interne, ne pas activer soi-même : le dossier heif/
_heif = ["dep:heifer-isobmff"]
```

Notes de câblage :

- La forme `crate?/feature` n’active la feature que si le crate est déjà présent : `tiff-jpeg` seul ne tire pas TIFF. Les miniatures JPEG des HEIC sont lues quand `heic` et `jpeg` sont actifs tous les deux.
- `avif-encoder` et `webp-encoder` compilent le décodeur **de leur propre codec** jusqu’aux crates `-common`. `heic-encoder` continuera à le faire, puisque `heifer-hevc-common` n’est pas prévu. Dans tous les cas, aucun autre codec n’est tiré.
- PNG a toujours besoin de `heifer-deflate` : tous les fichiers PNG sont compressés ainsi.
- `heifer-tiff` devra séparer la lecture et l’écriture des compressions JPEG et WebP pour qu’un build qui ne fait qu’écrire n’ait aucun décodeur.

### Exemples

```toml
# Lire des AVIF, sans HEVC
heifer = { version = "2", features = ["avif"] }

# Écrire des AVIF, sans HEVC
heifer = { version = "2", features = ["avif-encoder"] }

# Lire des HEIC, sans encodeur
heifer = { version = "2", features = ["heic"] }

# Écrire des WebP, rien d'autre
heifer = { version = "2", features = ["webp-encoder"] }

# Lire des photos d'iPhone et de Fujifilm
heifer = { version = "2", features = ["heic", "jpeg"] }

# Lire des HEIC et les convertir en AVIF
heifer = { version = "2", features = ["heic", "avif-encoder"] }
```

### Ce que `default = []` garantit, et sa limite

- `features = ["avif"]` suffit : plus besoin de `default-features = false`, et aucun codec ne vient par oubli.
- **Cargo additionne les features de tout le projet.** Si une autre dépendance active `heifer/heic`, HEVC revient, et `heifer` ne peut pas l’empêcher. Le projet peut le vérifier avec `cargo tree -i heifer-hevc-dec`, qui ne doit rien trouver.
- Les bibliothèques qui dépendent de `heifer` doivent donc laisser le choix du codec à leurs utilisateurs. La documentation doit le dire.

Le coût est l’accueil : `cargo add heifer` seul ne décode rien. Pour compenser :

1. le README commence par `cargo add heifer --features heic` et `cargo add heifer --features avif` ;
2. chaque exemple indique sa feature ;
3. un fichier reconnu mais non pris en charge donne une erreur qui nomme la feature à activer ;
4. docs.rs montre tout (`all-features = true`) ;
5. `heifer-cli` et `heifer-js` listent leurs features.

### La surface publique ne dépend pas des features

`open`, `decode` et `encode` existent toujours. Sans le codec voulu, elles renvoient « support non compilé, activez `heic` ». Pour cela, la façade reconnaît les formats à leurs premiers octets sans aucun crate de conteneur. Cette détection sert seulement à nommer le format : pour `mif1`, le codec n’est connu qu’après lecture de `meta`.

### 3.1 Politique d’ajout de codec et de feature

- Un nouveau codec a son crate et **ses propres features**, une pour lire et une pour écrire. Il ne rejoint jamais une feature existante ni `default`.
- Une feature n’active jamais un autre codec que celui de son nom.
- Un encodeur n’active pas le décodeur : l’utilisateur prend les deux s’il veut les deux.

### 3.2 Compression et Brotli

- **Avant la 2.0 (fait le 2 janvier 2027)** : les items `unci` en deflate et zlib sont lus avec `heifer-deflate` au lieu de `miniz_oxide`, avec la même limite de taille.
- **En 2.0** : retirer `brotli-decompressor`. Les items `unci` en `brot` ne sont plus lus ; le dire dans le guide de migration.
- **Après la 2.0** : `heifer-brotli`, avec une feature `unci-brotli`.

## 4. Modèle de données public à figer en 2.0

Le modèle public doit être pensé **complet dès la 2.0**, même si tous les codecs ne remplissent pas encore tous les champs. Sinon, un futur codec qui apporte du HDR, du flottant, des calques ou du streaming forcera une rupture d’API.

Règles générales :
- tous les enums/structs susceptibles de grandir sont `#[non_exhaustive]` ;
- les champs internes sont privés ou accessibles par accesseurs/builders ;
- aucun type de crate codec n’apparaît dans l’API publique ;
- les types publics contiennent les données, pas les structures internes des codecs ;
- les méthodes de commodité (`to_rgba8`, etc.) sont séparées du modèle natif. `to_rgba8()` marche toujours : la conversion YCbCr ↔ RGB de base (matrices BT.601, BT.709, BT.2020, plage, profondeur) est dans `heifer-core`. ICC, primaires et gamuts sont dans le module `color` ; sans la feature `color`, `to_srgb` et les conversions d’espace renvoient une erreur qui la nomme.

### 4.1 Image et pixels

- `Image` : dimensions, orientation, format d’échantillon, disposition des canaux, plans de pixels, alpha.
- `SampleFormat` : stockage en `U8`, `U16` ou `F32`, extensible. La **profondeur logique** (1 à 16 bits) est un champ séparé : du 10 bits est stocké en `U16`. `F16`, les entiers signés et `F64` pourront s’ajouter plus tard.
- `PixelLayout` : **peu de combinaisons, toutes prises en charge partout** : gris, gris + alpha, RGB et RGBA entrelacés ; YCbCr planaire en 4:2:0, 4:2:2 ou 4:4:4, avec plan alpha optionnel. Les palettes sont converties en RGB(A) au décodage. Les sous-échantillonnages rares du JPEG sont ramenés à 4:4:4. Les échantillons TIFF de plus de 16 bits restent lisibles avec `heifer-tiff` directement. Toute autre combinaison est refusée à la construction, pour que le recadrage, la rotation et les encodeurs n’aient pas de cas non gérés.
- Données natives par plan, pour ne pas perdre le lossless, le HDR ou le YCbCr natif ; conversions uniquement à la demande.
- `AlphaMode` : absent, droit, prémultiplié, plan séparé/auxiliaire ; couleur de fond éventuelle.
- `ImageInfo` / `ImageDescriptor` : dimensions, rectangle de crop, transformations appliquées ou brutes (rotation, miroir, orientation), référence de source.
- `Image` peut être une image complète ou une vue/region décodée ; les métadonnées de région doivent être distinctes des pixels.

### 4.2 Couleur et HDR

- `ColorInfo` : profil ICC brut, CICP/nclx (primaires, transfert, matrice, plage complet/limite), espace couleur dérivé (sRGB, Display P3, Rec. 2020, etc.), point blanc, chroma location.
- **Source canonique du profil ICC** : `ColorInfo` (le bloc brut du conteneur reste conservé dans `Metadata` pour le remux, sans servir de seconde source de vérité pour la conversion).
- `HdrInfo` : PQ/HLG, mastering display (SMPTE ST 2086), MaxCLL/MaxFALL, métadonnées dynamiques HDR, état de tone mapping. **Les images** (alternative HDR, gain map) ne sont pas dupliquées dans `HdrInfo` : elles sont portées par `AuxiliaryImage`/`GainMap` et référencées par identifiant.
- `GainMap` : métadonnées de la gain map (min/max, gamma, offset, canaux, espace couleur, mode d’application) et références vers l’image de gain map et l’image de base/alternate, portées dans les images auxiliaires.
- `ColorManagement` / options : conversion cible, appliquer ou non le profil ICC, tone mapping, premultiply, conversion alpha.
- Ne pas cacher la couleur dans `Image` : `Image` référence `ColorInfo` et `HdrInfo` séparément.

### 4.3 Alpha, profondeur, auxiliaires et images dérivées

- `AuxiliaryImage` : type (alpha, profondeur, disparité, gain map, HDR alternate, vignette, preview, masque, autre type opaque), `Image` associée, libellé/identifiant, relation à l’image source.
- `DepthInfo` : profondeur de bits, near/far, unités, baseline, représentation (Z, disparité, profondeur normalisée), plage valide.
- Images dérivées et structure de conteneur : grille (lignes/colonnes/tuiles), overlay, transformation, image source, item parent, ID d’item, propriétés de conteneur nécessaires à l’inspection et au remux.
- `Thumbnail` / `Preview` : dimensions, format, crop, sélection de la plus adaptée.
- Plusieurs images auxiliaires du même type doivent être représentables sans ambiguïté.

### 4.4 Séquences, animation et multi-images

- `Sequence` : uniquement temporel : dimensions de canvas, nombre de boucles (infini/fini), durée totale, timescale. Les frames se lisent **une à une avec un itérateur** ; rien n’oblige à toutes les garder en mémoire. Le blend/disposal APNG/WebP est porté par `Frame` ; le même modèle servira à un futur codec GIF.
- Vues stéréo : `Eye` (gauche/droite) et la lecture par paires existent déjà dans `sequence.rs` et doivent rester.
- `Frame` : image ou référence d’image, durée/instant de présentation, rectangle et décalage dans le canvas, méthode de disposition/blend (APNG/WebP/GIF), alpha.
- `FrameTiming` : rationnel (numérateur/dénominateur) pour éviter les arrondis.
- Métadonnées et couleur au niveau séquence et au niveau frame si le format les surcharge.
- `ImageCollection` : pages TIFF, images multiples, collections **non temporelles**, type distinct de `Sequence`. Pas de timing implicite ni de boucle.
- Pistes/`TrackInfo` pour les conteneurs à pistes (`.heics`/`.avis`) : type de piste, description d’échantillon, synchronisation, éventuels échantillons non décodés à préserver pour le remux.
- Pas d’audio dans le modèle tant que heifer reste une bibliothèque d’images ; les pistes non image peuvent être ignorées ou préservées comme données brutes de remux.

### 4.5 Métadonnées

- `Metadata` : blocs bruts typés + vues typiques couramment utilisées. **Les blocs bruts sont toujours extraits et conservés** par les conteneurs, même sans la feature `metadata` ; le parsing vers les vues typiques et l’édition nécessitent cette feature.
- Blocs bruts : EXIF/TIFF IFD, XMP, IPTC IIM, ICC, commentaires, chunks PNG (`tEXt`, `zTXt`, `iTXt`, `pHYs`, `tIME`, `gAMA`, `cHRM`, `sRGB`, `eXIf`, `acTL`, etc.), chunks RIFF/WebP (`EXIF`, `XMP `, `ICCP`, etc.), marqueurs JPEG (`APPn`, `COM`), tags TIFF, propriétés HEIF. Les blocs inconnus doivent être conservés tels quels pour le remux.
- Vues typiques : orientation, appareil, date de prise de vue, GPS (optionnel), chaîne logicielle, droits/auteur, description, profil couleur.
- Politique de métadonnées : conserver tout, copier une liste, retirer tout, ou préserver les blocs bruts sans les interpréter.
- Permettre l’édition/remplacement de blocs sans décoder l’image quand le conteneur le permet : l’API publique doit exposer une opération de modification des métadonnées/du conteneur (pas seulement `remux`), ou `RemuxOptions` doit porter ces modifications.

### 4.6 Informations conteneur, codec et capacités

- `Format` non exhaustif : HEIC/HEIF, AVIF, WebP, PNG/APNG, JPEG, TIFF, futurs formats.
- `EncodeCodec` non exhaustif : HEVC, AV1, JPEG, PNG, WebP, TIFF, futurs codecs.
- `ContainerInfo` / `ProbeInfo` : marques `ftyp` et compatibles, liste d’items/pistes (chacun avec type d’item, `CodecInfo`, dimensions, grille, auxiliaire/profondeur, nombre de frames), présence de métadonnées, taille de fichier ; utilisable sans décoder les pixels. Les informations codec ne sont pas dupliquées à plat dans `ContainerInfo` : elles vivent dans les `CodecInfo` des items/pistes.
- `CodecInfo` : codec (FourCC), profil, niveau/tier, bit depth, chroma, indicateur lossless, paramètres de séquence/bitstream utiles au diagnostic.
- `Capabilities` : décodage/encodage fixe, décodage/encodage séquence, alpha, animation, HDR, gain map, profondeur, lossless, métadonnées, preview, région, threads.
- `remux` / inspection : possibilité de lire et réécrire le conteneur et les métadonnées sans réencoder les pixels.
- Données de protection/chiffrement ou de marques inconnues : à préserver ou signaler comme non supportées, sans exposer de types internes.

### 4.7 Options et contrôle du décodage

- `DecodeOptions` : limites de dimensions/pixels/mémoire, nombre max d’items/frames, threads, format de sortie souhaité, conversion couleur, appliquer ou non l’orientation, premultiply/fond, sélection de couche/auxiliaire/thumbnail, politique de métadonnées, région d’intérêt, taille max de preview.
- `DecodeControl` : annulation coopérative, progression (octets lus, items/frames traités, étape), éventuel budget/deadline ; doit rester utilisable sans threads et sur wasm.
- `DecodeProgress` : événements de progression stables et extensibles.
- Pas de type `Decoded` qui réunirait tout : `decode()` renvoie une `Image`, et le fichier ouvert (section 5.1) donne le reste à la demande (séquence, pages, métadonnées, auxiliaires, avertissements).
- `Limits` : type partagé pour les plafonds mémoire/pixels/allocations, réutilisé par tous les codecs, décodage **et** encodage.
- En interne, limites, annulation et threads voyagent ensemble, au décodage comme à l’encodage.

### 4.8 Options et contrôle de l’encodage

- **Le codec est toujours donné** : `EncodeOptions::new(EncodeCodec::Av1)`, sans `Default`. Aujourd’hui le codec par défaut est HEVC, donc un build sans HEVC échouerait avec les options par défaut.
- `EncodeOptions` : codec, qualité/effort/vitesse, lossless, bit depth, format d’échantillon, chroma, bitrate, tuiles/grille, threads, progressif/entrelacé, animation (boucles, durées), couleur/ICC, HDR/gain map, alpha, profondeur, métadonnées à copier/retirer, marque de conteneur, options spécifiques au codec.
- L’encodage a les mêmes garanties que le décodage : limites de mémoire, annulation, progression et threads.
- Les options spécifiques à un codec doivent être ajoutables sans casser `EncodeOptions` : champs `non_exhaustive`, builders, ou sous-structures dédiées dans la façade.
- `Encoded` (type public unique, pas d’alternative `EncodeResult`/`Vec<u8>`/types séparés) : octets, `ContainerInfo` de sortie, avertissements ; prévoir un accesseur `into_bytes`/`as_bytes` pour le cas minimal. Les fonctions publiques d’encodage renvoient toujours `Encoded`.
- Les options ne doivent jamais exposer de types des crates codecs internes.

### 4.9 Erreurs, avertissements et features

- `Error` non exhaustif : données invalides, fichier tronqué, format non reconnu, feature non compilée avec indication de la feature à activer, limite dépassée, paramètre non supporté, allocation/mémoire impossible, erreur interne contrôlée.
- `Warning` / diagnostics non bloquants : blocs de métadonnées inconnus, propriétés ignorées, conversion couleur approximative, etc.
- `Result<T>` stable ; les messages d’aide (« activez `heic` ») sont dans l’affichage et ne dépendent pas de types internes.
- `FormatSupport` indique ce qui est compilé/activé dans cette build (décodage, encodage, features) ; `Capabilities` décrit ce que le format/codec choisit supporte (alpha, animation, HDR, gain map, profondeur, lossless, région, threads, etc.). Les deux types sont extensibles et ne dépendent pas des features pour exister.

## 5. Lecture, choix du codec et écriture

La première version de ce plan avait un trait `FormatAdapter` de huit méthodes qui prenaient toutes `&[u8]`, et une table `&dyn FormatAdapter`. Elle est abandonnée pour deux raisons :

- elle ne couvrait ni `Read + Seek`, ni le décodage image par image, ni les vues stéréo, ni `Viewer` ;
- une table dynamique garde dans le binaire toutes les méthodes qu’elle référence, même jamais appelées.

### 5.1 Un fichier ouvert

```rust
let mut file = heifer::open(&bytes)?;       // octets en mémoire, sans copie
let mut file = heifer::open_reader(reader)?; // Read + Seek, lit seulement le nécessaire

file.info()?;             // dimensions, format, items : sans décoder
file.image()?;            // l'image principale
file.region(region)?;     // seulement les tuiles utiles
file.thumbnail()?;        // Option<Image>
file.frames()?;           // itérateur, une image à la fois
file.metadata()?;
```

- Les options, limites et l’annulation se donnent à l’ouverture (`open_with_options`) et valent pour toutes les méthodes.
- `heifer::decode(&bytes)` reste, en raccourci de `open(&bytes)?.image()`.
- `Viewer` devient un fichier ouvert plus son cache de tuiles.
- Les vues stéréo passent par `frames()` ou une méthode proche ; les pages TIFF par `page_count()` et `page(n)`.
- Chaque opération est une fonction séparée, pour que le code non appelé disparaisse du binaire.
- Cela remplace les familles actuelles `decode_*`, `decode_reader_*`, `*_with_options` et `*_with_control`.

Côté code, `reader.rs` sait déjà dresser la liste des octets utiles, les charger dans un petit tampon et les donner au même décodeur : `heif/` reprend ce mécanisme. Un format qui ne sait pas lire par morceaux charge le fichier entier, dans la limite de mémoire donnée.

Noms et signatures exacts : à figer après le prototype (section 9, étape 3).

### 5.2 Un `match` par item

```rust
match item_type {
    #[cfg(feature = "heic")]
    b"hvc1" => hevc::decode(..),
    #[cfg(feature = "avif")]
    b"av01" => av1::decode(..),
    #[cfg(feature = "jpeg")]
    b"jpeg" => jpeg::decode(..),
    b"unci" => unci::decode(..),
    _ => Err(..), // nomme la feature manquante
}
```

Tous les codecs sont dans le workspace et connus à la compilation : ni trait public, ni registre, ni crate d’interface ne sont utiles. Les `cfg` de codec restent dans un module par codec, pas éparpillés dans tout `heif/`.

### 5.3 Ajouter un codec

1. son crate ;
2. ses features dans `heifer` ;
3. une branche dans le `match` et une variante dans les enums `#[non_exhaustive]`.

Aucune signature publique existante ne change.

### 5.4 Règles

- Limites, annulation et threads passent par les types de `heifer-core`, au décodage comme à l’encodage.
- Chaque crate convertit ses types vers ceux de `heifer-core` à sa frontière. Aucun type de codec n’apparaît dans l’API de `heifer`, erreurs comprises.
- Un fichier malformé renvoie une erreur, jamais un panic.

## 6. Plateforme, 100 % safe Rust, sans C

Principes non négociables :
- `#![forbid(unsafe_code)]` dans tout le workspace, ou `unsafe_code = "forbid"` en lint workspace.
- Aucun C/C++, aucune liaison FFI, aucun build script qui compile du C, aucun assembleur inline.
- Aucun décodeur/encodeur externe dans les crates heifer : les codecs et la compression sont dans le workspace.
- Pas de `unsafe` indirect via une dépendance de codec : les crates codecs (ainsi que `heifer-core`, `heifer-isobmff` et `heifer-deflate`) n’ont aucune dépendance externe.
- `heifer-image` est la seule porte externe optionnelle, et c’est un crate **en aval** : il dépend de `heifer` et de `image`, jamais l’inverse (pas de cycle, pas de feature `image` dans la façade). Si `image` ou ses dépendances contiennent de l’`unsafe` ou du C, ce n’est pas dans le périmètre « 100 % heifer » ; à documenter clairement.

Décisions plateforme validées pour la 2.0 :

| Sujet | Décision retenue |
|---|---|
| `no_std` + `alloc` | **Non** : pas de support `no_std`/`alloc` pour l’instant. La bibliothèque assume `std` (`wasm32-unknown-unknown` inclut `std`). On garde néanmoins `heifer-core` et les codecs sans accès aux fichiers, au réseau ni à l’environnement : la façade accepte un `Read + Seek` fourni par l’appelant. |
| `wasm32-wasi` | **Non pour l’instant** : ce n’est pas une cible supportée en 2.0. La bibliothèque sans I/O facilitera un éventuel ajout plus tard, mais ce n’est pas prévu. |
| Threads | **Validé, on garde** : options de threads dans `DecodeOptions` ; `std::thread::scope` (safe Rust), fallback séquentiel pour wasm ; pas de crate externe type rayon nécessaire. |
| SIMD explicite | **Non** : pas de SIMD explicite. Les intrinsics exigent `unsafe`, `std::simd` exige nightly : incompatible avec le stable et le 100 % safe. Laisser LLVM auto-vectoriser ; pas d’asm. |
| MSRV | **Validé** : MSRV 1.88 / édition 2024, pas de nightly, pas d’API instable. Un futur codec ne doit pas élever la MSRV globale sans décision explicite. |
| Limites mémoire, annulation, preview/région | **Validé, on garde** : à garder/renforcer dans `heifer-core` : `Limits`, `DecodeControl`, `DecodeOptions`. |
| Streaming/progressif | **Validé** : pas nécessaire en 2.0, mais à ne pas interdire. Concevoir les types et traits pour pouvoir ajouter une API additive plus tard ; ne pas promettre le streaming en 2.0 si ce n’est pas fait. |
| Allocateur custom / GPU / FFI / asm | **Non** : refusé. Complexité inutile ou contraire au safe Rust/no C. |
| Plugins dynamiques | **Non** : refusé. Inutile puisque tous les codecs sont à toi ; incompatible avec wasm et la stabilité. |
| `panic = "abort"`, LTO, `opt-level = "z"` | **Validé** : utile pour la taille wasm, mais ce sont des réglages de profil de build. À mettre dans le build `heifer-js`/release, pas dans l’architecture. |

## 7. Garde-fous CI

- **Aucun codec sans demande** : pour chaque feature de lecture et d’écriture activée seule, la CI compare les crates `heifer-*` de `cargo tree` à une liste attendue, et échoue au moindre crate en plus. Un nouveau codec doit y ajouter ses lignes.
- `default = []` ne contient que `heifer-core`.
- Clippy et tests pour `[]`, chaque décodeur seul, chaque encodeur seul, `heic,avif`, `heic,jpeg`, `heic,avif-encoder`, puis les options `color`, `metadata`, `hdr`, `unci-compression` et `tiff-*`. La CI teste déjà une bonne partie de ces builds.
- Après les crates `-common` : `avif-encoder` et `webp-encoder` seuls ne contiennent plus leur décodeur.
- Aucune dépendance externe dans les crates de codec et de format.
- **Taille** du binaire et du module wasm par variante, avec une alerte en cas de hausse nette.
- `cargo-semver-checks` sur `heifer` et sur les crates autonomes (section 8).
- Aucun type d’un crate interne dans les signatures publiques.

## 8. Stabilité

- **Deux sortes de crates :**
  - **autonomes**, avec leur propre semver et leur documentation : `heifer`, les crates HEVC, AV1 et WebP, `heifer-png`, `heifer-jpeg`, `heifer-tiff`, `heifer-deflate` et `heifer-isobmff`. Ils sont déjà publiés et présentés comme utilisables seuls ;
  - **internes**, publiés seulement pour Cargo et sans promesse d’API : les crates `-common`. La première ligne de leur README le dit.
- **Modules partagés avec les encodeurs** : ceux des décodeurs HEVC, AV1 et WebP sont publics pour que l’encodeur y accède. Ils sont hors contrat et marqués ainsi dans la documentation.
- **Versions exactes** (`=x.y.z`) entre crates du workspace ; un crate n’avance que s’il change.
- **`#[non_exhaustive]`** sur ce qui peut grandir : `Format`, `EncodeCodec`, `Error`, options, métadonnées, couleur.
- **Options par builder**, pour ajouter un réglage sans casser les appels existants.
- **La surface publique ne dépend pas des features.**
- **Ajouter un codec** ajoute un crate, une feature et une variante, sans changer de signature.

## 9. Étapes

Chaque étape laisse `main` en état de marche. Les étapes 1 et 2 peuvent sortir en 1.x ; ce qui casse l’API ou les défauts reste sur une branche 2.0.

1. **Compression `unci` (1.x), faite** : `heifer-deflate` remplace `miniz_oxide`.
2. **Découpage interne (1.x)**
   - ranger `heif.rs`, `reader.rs` et `sequence.rs` dans `heif/`, avec un fichier par codec ;
   - donner à `heifer` ses types d’image natifs et supprimer `no_hevc.rs`, en mesurant la vitesse ;
   - ranger la couleur, les métadonnées et le HDR dans leurs dossiers ;
   - séparer `decode` et `encode` dans PNG, JPEG et TIFF, et rendre les compressions de TIFF optionnelles. Ces crates publiés gardent tout par défaut en 1.x. `heifer_deflate::copy`, dont LZMA et Zstandard ont besoin, passe alors dans `heifer-core`.
3. **Prototype de `open()`**
   - sur HEIF (lecture partielle, miniature JPEG, séquence) et sur TIFF (pages, régions) ;
   - comparer vitesse, mémoire et taille à la 1.x avant de figer l’API.
4. **Features de la 2.0 (branche 2.0)**
   - encodeurs sans HEVC, `heic-encoder` à la place de `encoder`, `default = []` ;
   - contrôles CI de la section 7. Ce travail est petit et ne dépend pas de l’étape 3.
5. **API de la 2.0 (branche 2.0)**
   - modèle de données de la section 4, `open()`, erreurs, options ;
   - `image` sort de la façade vers `heifer-image` ;
   - guide de migration et mise à jour de `heifer-cli` et `heifer-js`.
6. **Crates `-common`** pour WebP puis AV1, à faire avant ou après la sortie de la 2.0.

### Ce que les crates `-common` rapportent

Ils ne servent **pas** à séparer AVIF de HEVC. Ils évitent seulement à un encodeur de compiler tout le décodeur de son propre codec, et le gain varie :

| Codec | Partagé (ordre de grandeur) | Avis |
|---|---|---|
| WebP | 0,9 k lignes sur 6,6 k | rentable et simple : commencer par lui |
| AV1 | 10 à 11 k sur 28,9 k | rentable, mais plus long |
| HEVC | 15 à 19 k sur 27,8 k | gain trop faible : pas fait |

Les tests d’aller-retour gardent le décodeur en `dev-dependencies`. L’effet sur le binaire sera plus faible que sur la compilation, puisque le code inutilisé est déjà en partie retiré.

## 10. Versions

- **1.13.0 (sortie)** : `jpeg` hors des défauts. Le découplage des encodeurs a été annulé pour respecter le semver.
- **1.x** : étapes 1 et 2, sans changement d’API ni de défauts.
- **2.0** : étapes 4 et 5, après le prototype de l’étape 3.
- **Après la 2.0** : `heifer-brotli` et nouveaux codecs, toujours en ajout.

### Ce qui casse en 2.0

| Avant | Après |
|---|---|
| `heifer = "1"` lit HEIC et AVIF, écrit HEIC | choisir les features, par exemple `["heic", "avif", "heic-encoder"]` |
| `encoder` | `heic-encoder` |
| `avif-encoder` donne aussi HEIC et la lecture AVIF | ajouter `heic`, `heic-encoder` ou `avif` si besoin |
| `EncodeOptions::new()` choisit HEVC | donner le codec |
| `decode_reader_*`, `*_with_options`, `*_with_control` | méthodes du fichier ouvert |
| feature `image` | crate `heifer-image` |
| items `unci` en Brotli | non lus jusqu’à `heifer-brotli` |

### Résultat attendu

- `default = []` : seulement `heifer-core` ;
- AVIF seul, lecture ou écriture : aucun crate HEVC ;
- aucune dépendance externe, quel que soit le format ;
- `to_rgba8()` marche avec n’importe quel codec ;
- ajouter un codec ne change aucune signature publique.

## 11. Reste à confirmer

Le prototype de l’étape 3 dira si `open()` tient ses promesses. Trois choix de détail sont proposés et pas encore validés : les formats de pixels (section 4.1), le codec toujours donné à l’encodage (section 4.8) et l’abandon du type `Decoded` (section 4.7).
