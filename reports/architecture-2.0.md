# Architecture 2.0 de heifer

Le vrai sujet n’est pas les codecs eux-mêmes : ils sont déjà purs, sans C ni `unsafe`. Ce qui bloque la taille et le temps de compilation, c’est **la façade monolithique et le sens des dépendances**. Une 2.0 bien conçue doit rendre la façade thin et stable, et faire des codecs des plugins optionnels derrière une interface interne.

## 1. Ce qui bloque aujourd’hui

| Problème | Preuve / conséquence |
|---|---|
| **Défauts trop lourds** | `default = ["heic", "encoder", "avif", "jpeg", "unci-compression"]` compile l’encodeur HEVC, le décodeur AV1, JPEG et Brotli pour quelqu’un qui veut juste lire un HEIC. |
| **Dépendances externes inutiles** | `unci-compression` tire `miniz_oxide`, `brotli-decompressor`, `adler2`, `alloc-no-stdlib`, `alloc-stdlib` — alors que `heifer-deflate` existe déjà, sans aucune dépendance. |
| **Encodeurs dépendants des décodeurs** | `heifer-hevc-enc` dépend de `heifer-hevc-dec` (27,8 k lignes), `heifer-av1-enc` de `heifer-av1-dec` (28,9 k), `heifer-webp-enc` de `heifer-webp-dec` (6,6 k). Un build encode-only compile tout le décodeur. |
| **Dépendances croisées entre formats** | `heifer-tiff` dépend toujours de `heifer-jpeg`, `heifer-webp-dec` et `heifer-deflate`, même pour un TIFF non compressé. |
| **Crates mixtes décodeur+encodeur** | `heifer-png`, `heifer-jpeg`, `heifer-tiff` compilent leur encodeur même quand seul le décodage est activé. |
| **Façade monolithique** | `crates/heifer` fait 25,9 k lignes : `heif.rs` 5 k, `icc.rs` 3,4 k, `encode.rs` 2,3 k, `sequence.rs` 1,7 k, `color.rs` 1,8 k. Les `cfg(feature)` sont éparpillés dans ces gros fichiers. Ajouter un codec oblige à modifier la façade, `encode.rs`, `sequence.rs`, `format.rs`, `lib.rs`… |
| **Fuite par unification Cargo** | Si une bibliothèque écrit `heifer = "2"` avec des défauts non vides, toutes les applications en dessous héritent de ces codecs. Impossible à empêcher côté code : seule une façade aux défauts vides règle ça. |

Ce qui est déjà bon et à garder comme base :
- `heifer-core` : zéro dépendance ;
- `heifer-isobmff` : déjà indépendant des codecs ;
- `heifer-deflate` : zéro dépendance ;
- les codecs : purs, wasm-ready, sans C.

Il ne faut **pas réécrire les algorithmes des codecs**. Il faut réécrire les frontières entre crates et la façade.

## 2. Architecture cible

Une seule règle : **les dépendances vont toujours du format vers le codec, jamais l’inverse, et la façade ne connaît aucun codec**.

```text
heifer                         façade publique stable, dispatch, options, features
├── heifer-core                types publics (Image, Sample, séquence, erreurs, limites)
├── heifer-codec-api           traits internes scellés (FormatAdapter, ItemCodec, capabilities)
├── heifer-heic                entrée de format HEIF ↔ HEVC (features decode/encode)
│   ├── heifer-heif            conteneur HEIF codec-agnostique : items, grilles, alpha, aux, profondeur, séquences, métadonnées
│   │   ├── heifer-isobmff     boîtes ISOBMFF pures, zéro codec
│   │   └── heifer-unci        optionnel, feature unci
│   ├── heifer-hevc-dec
│   └── heifer-hevc-enc        → heifer-hevc-common, pas hevc-dec
├── heifer-avif                entrée de format HEIF ↔ AV1 (features decode/encode)
│   ├── heifer-heif (partagé)
│   ├── heifer-av1-dec
│   └── heifer-av1-enc         → heifer-av1-common, pas av1-dec
├── heifer-jpeg                features decode/encode
├── heifer-webp                conteneur RIFF + adaptateur
│   ├── heifer-webp-dec
│   └── heifer-webp-enc        → heifer-webp-common
├── heifer-png                 features decode/encode
├── heifer-tiff                features decode/encode + compression optionnelle (deflate/jpeg/webp)
├── heifer-deflate             zlib/deflate, zéro dépendance
├── heifer-unci                compression unci optionnelle (déflate via heifer-deflate)
├── heifer-brotli              différé après la 2.0 (remplace brotli-decompressor)
├── heifer-color               ICC/CICP, espaces couleur, conversion
├── heifer-metadata            EXIF/XMP/IPTC : parsing et édition typés
├── heifer-hdr                 PQ/HLG, tone mapping, application/écriture des gain maps
├── heifer-cli
└── npm/                       heifer-js

hors façade :
heifer-image → heifer + image   (crate d’intégration optionnel, en aval ; jamais une dépendance de heifer)
```

Points clés :

- **Les types publics sont définis dans `heifer-core`** et ré-exportés par `heifer`. `heifer-codec-api` dépend de `heifer-core`, les adaptateurs et codecs dépendent de `heifer-core`/`heifer-codec-api`, et **aucun crate interne ne dépend de `heifer`** : pas de cycle. La façade ne possède pas de types publics propres.
- **`default = []` ne tire que `heifer-core` et `heifer-codec-api`** : aucun conteneur (`heifer-isobmff`, `heifer-heif`), aucun codec. Les conteneurs et adaptateurs ne sont dans le graphe que via les features de format.
- **`heifer-heif` ne dépend d’aucun codec.** Il expose des items compressés et reçoit un résolveur de codecs (`ItemCodecResolver`). `heifer-heic` fournit HEVC, `heifer-avif` fournit AV1, un futur `heifer-vvc` fournirait VVC.
- **`heifer-heic` et `heifer-avif` sont des entrées de format fines.** Ce sont eux qui relient le conteneur HEIF à un codec, pas la façade ; ils ne dupliquent pas le parsing HEIF. Plusieurs entrées HEIF activées ne doivent pas se marcher dessus : le format déclaré ou la détection doit désigner une seule entrée par fichier.
- **Les encodeurs ne dépendent plus des décodeurs.** Les tables, transforms, prédictions et helpers partagés partent dans `heifer-hevc-common` / `heifer-av1-common` / `heifer-webp-common`. Un build encode-only ne compile plus le décodeur complet.
- **`heifer-tiff` rend la compression optionnelle** : `deflate`, `jpeg`, `webp` deviennent des features du crate TIFF, pas des dépendances inconditionnelles.
- **Chaque crate de codec a `decode` et `encode` séparés**, soit par features internes (`default = []`, `#[cfg(feature = "decode")] mod decode;`), soit par crates `-dec`/`-enc`. PNG, JPEG et TIFF doivent au minimum être découpés par features.
- **La façade reste petite** : elle ne contient plus `heif.rs`, `icc.rs`, `color.rs`, `sequence.rs` métier. Elle ne garde que l’API publique (ré-export des types `heifer-core`), les options triviales, la détection de format et une table de dispatch.
- **Tous les codecs sont écrits dans le workspace heifer.** Aucun décodeur/encodeur externe : pas de `libheif`, `dav1d`, `zune-*`, `png` crate externe, `miniz_oxide` ni `brotli-decompressor`. `image` est uniquement une intégration optionnelle en aval (`heifer-image` dépend de `heifer` et de `image`) qui consomme les types et hooks heifer ; heifer ne décode jamais via `image`.

La façade a une table statique de type :

```rust
#[cfg(feature = "heic")]
const HEIC: &dyn FormatAdapter = &heifer_heic::ADAPTER;
```

Le détail des traits internes est en section 5. Ajouter un codec devient alors :
1. créer un crate adaptateur ;
2. ajouter une feature dans le `Cargo.toml` de la façade ;
3. ajouter une ligne dans la table de dispatch.

Aucune modification de `encode.rs`, `sequence.rs`, `heif.rs` ou de l’API publique. C’est ce qui garantit que tu n’auras plus besoin de changer d’architecture.

## 3. Modèle de features pour la 2.0

Je recommande `default = []` :

```toml
[features]
default = []

# Décodage (chaque feature n'active que son propre codec)
heic = ["dep:heifer-heic", "heifer-heic/decode"]
avif = ["dep:heifer-avif", "heifer-avif/decode"]
jpeg = ["dep:heifer-jpeg", "heifer-jpeg/decode"]
png = ["dep:heifer-png", "heifer-png/decode"]
tiff = ["dep:heifer-tiff", "heifer-tiff/decode"]
webp = ["dep:heifer-webp", "heifer-webp/decode"]

# Encodage : n'implique pas forcément le décodage
heic-encoder = ["dep:heifer-heic", "heifer-heic/encode"]
avif-encoder = ["dep:heifer-avif", "heifer-avif/encode"]
jpeg-encoder = ["dep:heifer-jpeg", "heifer-jpeg/encode"]
png-encoder = ["dep:heifer-png", "heifer-png/encode"]
tiff-encoder = ["dep:heifer-tiff", "heifer-tiff/encode"]
webp-encoder = ["dep:heifer-webp", "heifer-webp/encode"]

# Compression optionnelle de TIFF : explicite, jamais imposée par `tiff`
tiff-deflate = ["dep:heifer-tiff", "heifer-tiff/deflate"]
tiff-jpeg = ["dep:heifer-tiff", "heifer-tiff/jpeg", "jpeg"]
tiff-webp = ["dep:heifer-tiff", "heifer-tiff/webp", "webp"]

# Compression unci : active heifer-unci et la propagation vers les adaptateurs HEIF concernés
unci-compression = ["dep:heifer-unci", "heifer-heic?/unci", "heifer-avif?/unci"]   # propagation optionnelle ; brot après 2.0 via heifer-brotli

# Couleur, métadonnées, HDR : couches optionnelles, raw toujours préservé dans heifer-core
color = ["dep:heifer-color"]
metadata = ["dep:heifer-metadata"]
hdr = ["dep:heifer-hdr", "color"]

# Pas de feature fourre-tout de type full/all dans la façade.
# `heifer-image` est un crate en aval : il n'y a pas de feature `image` dans la façade.
# La CLI, les tests et la CI utilisent --all-features ou une liste explicite.
```

Notes de câblage :
- Les encodeurs TIFF avec compression JPEG/WebP ne doivent pas nécessairement tirer les décodeurs : les features internes de `heifer-tiff` doivent distinguer `jpeg-decode`/`jpeg-encode` et `webp-decode`/`webp-encode` (ou équivalent) si un build encode-only doit rester sans décodeur. Les features façade ci-dessus activent le codec complet pour rester simples ; à raffiner si nécessaire.
- `unci-compression` ne suffit pas à elle seule : `heifer-heic`/`heifer-avif` doivent propager l’activation `unci` à `heifer-heif` (qui possède `heifer-unci` en dépendance optionnelle), par exemple via leurs features internes. La feature façade active `heifer-unci` et cette propagation ; la commande exacte utilise les dépendances optionnelles faibles (`dep?/feature`) pour ne pas tirer HEIF si aucun format HEIF n’est activé.
- `heifer-color` n’est pas nécessaire pour lire les données natives : sans elle, `Decoded` contient les plans natifs et les informations de couleur brutes ; les conversions (dont ICC/CICP) et `to_rgba8` renvoient une erreur explicite « activez `color` ». `heifer-metadata` apporte le parsing/édition typés ; sans elle, les blocs bruts restent présents et copiables au remux. `heifer-hdr` dépend de `heifer-color`.

Pourquoi `default = []` :

- Aucun codec n’est imposé par défaut : un build AVIF seul n’embarque jamais HEIC/HEVC, même si une bibliothèque dépend de `heifer` sans préciser de features.
- `features = ["avif"]` suffit, sans `default-features = false` : impossible d’hériter de HEIC par accident.
- Les enjeux de brevets HEVC sont traités proprement : le code HEVC n’entre dans le graphe que si `heic` ou `heic-encoder` est explicitement demandé.
- Chaque codec est un choix explicite, adapté au wasm, aux serveurs et aux builds minimaux.
- La façade `heifer` avec `default = []` reste utilisable seule pour les types publics, les options et les erreurs, sans conteneur ni codec.

Exemples :

```toml
# AVIF seulement : aucun HEIC/HEVC, aucune dépendance externe
heifer = { version = "2", features = ["avif"] }

# HEIC seulement
heifer = { version = "2", features = ["heic"] }

# Les deux
heifer = { version = "2", features = ["heic", "avif"] }

# Plusieurs formats : les énumérer explicitement
heifer = { version = "2", features = ["heic", "avif", "png", "tiff"] }
```

Le seul coût de `default = []` est l’expérience `cargo add heifer` : la façade seule ne décode rien. À compenser par :

1. Un quickstart README avec `cargo add heifer --features heic` et `cargo add heifer --features avif`.
2. Tous les exemples de code incluent la feature, pas seulement `cargo add heifer`.
3. `docs.rs` avec `all-features = true`.
4. Un message d’erreur explicite quand un format est reconnu mais que sa feature n’est pas compilée, par exemple un `Display` qui indique d’ajouter `features = ["heic"]`.
5. `heifer-cli` et `heifer-js` activent les features nécessaires par variante.

Vérification possible : `cargo tree -i heifer-hevc-dec` doit ne rien retourner pour un build AVIF seul.

Ajouter aussi une règle forte : **la surface publique de l’API ne dépend pas des features**. `decode`, `decode_sequence`, `encode` existent toujours ; si le codec correspondant n’est pas compilé, elles renvoient une erreur de type « support non compilé » (ou `Error::Unsupported` avec un message explicite). Les features ne font que choisir les implémentations enregistrées. Ça évite les signatures différentes selon les features et les surprises de compilation.

Pour que le message « activez `heic` » fonctionne même avec `default = []` (aucun crate conteneur compilé), la détection minimale par magic/brand (`ftyp`, signature PNG/JPEG/RIFF…) doit rester dans `heifer-core` ou dans la façade sous forme de sniffing pur sans dépendance. Le sniffing ne fait que nommer le format et la feature attendue ; il ne remplace pas la validation faite par les conteneurs réels.

### 3.1 Politique d’ajout de codec et de feature

- Un nouveau codec = nouveau crate codec + adaptateur + **nouvelle feature** + une ligne de registre.
- Ne jamais ajouter un nouveau codec à une feature existante (`heic`, `avif`, `unci-compression`, etc.).
- Ne jamais ajouter un codec à `default` : `default = []` reste vide.
- Pas de feature `full`/`all` dans la façade : c’est un défaut déguisé et elle grandirait toute seule. Si une feature de confort est vraiment utile, elle doit être nommée clairement, documentée comme grandissante, et ne pas être recommandée pour les builds sensibles aux brevets ou à la taille.
- La CLI, les tests et la CI utilisent `--all-features` ou une liste explicite de features.
- Un encodeur n’implique pas le décodeur du même codec ; l’utilisateur choisit les deux s’il veut les deux.

### 3.2 Compression et Brotli : décision validée

- **Avant la 2.0** : supprimer `miniz_oxide` de la façade et utiliser `heifer-deflate` pour les items `unci` compressés en deflate/zlib. C’est peu de travail et ça supprime quatre dépendances externes.
- **Pour la 2.0** : ne pas embarquer `brotli-decompressor`. Le support `brot` des items `unci` n’est pas livré en 2.0 ; la feature `unci-brotli` n’existe pas encore.
- **Après la 2.0** : ajouter `heifer-brotli` puis la feature additive `unci-brotli = ["unci-compression", "heifer-unci/brotli"]`. Ce sera un ajout de codec/feature, pas un changement d’architecture ni d’API.
- Si `brot` est retiré en 2.0, le noter dans le CHANGELOG de migration : c’est un changement de comportement de la 2.0, acceptable dans une majeure.

## 4. Modèle de données public à figer en 2.0

Le modèle public doit être pensé **complet dès la 2.0**, même si tous les codecs ne remplissent pas encore tous les champs. Sinon, un futur codec qui apporte du HDR, du flottant, des calques ou du streaming forcera une rupture d’API.

Règles générales :
- tous les enums/structs susceptibles de grandir sont `#[non_exhaustive]` ;
- les champs internes sont privés ou accessibles par accesseurs/builders ;
- aucun type de crate codec n’apparaît dans l’API publique ;
- les types publics contiennent les données, pas les structures internes des codecs ;
- les méthodes de commodité (`to_rgba8`, etc.) sont séparées du modèle natif.

### 4.1 Image et pixels

- `Image` : dimensions, orientation, format d’échantillon, disposition des canaux, plans de pixels, alpha.
- `SampleFormat` : format de stockage `U8`, `U10`, `U12`, `U14`, `U16`, `F16`, `F32` (extensible). La **profondeur logique** par plan (ex. 1/2/4 bits PNG/TIFF, 10 bits stocké sur 16) est un champ séparé : soit les valeurs sont dépaquetées en `U8` avec profondeur logique 1/2/4, soit un futur codec ajoute une variante additive (enum non exhaustif). Les entiers signés et `F64` peuvent être ajoutés de la même façon plus tard.
- `PixelLayout` / `Plane` : entrelacé ou planaire, gris, gris+alpha, RGB, RGBA, YCbCr, indexé/palette (utile PNG palette/GIF futurs), sous-échantillonnage chroma 4:2:0/4:2:2/4:4:4, profondeur de bits par plan, taille et éventuellement stride/alignement.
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

- `Sequence` : uniquement temporel — liste ordonnée de frames, dimensions de canvas, nombre de boucles (infini/fini), durée totale, timescale. Le blend/disposal APNG/WebP est porté par `Frame` ; le même modèle servira à un futur codec GIF.
- `Frame` : image ou référence d’image, durée/instant de présentation, rectangle et décalage dans le canvas, méthode de disposition/blend (APNG/WebP/GIF), alpha.
- `FrameTiming` : rationnel (numérateur/dénominateur) pour éviter les arrondis.
- Métadonnées et couleur au niveau séquence et au niveau frame si le format les surcharge.
- `ImageCollection` : pages TIFF, images multiples, collections **non temporelles**, type distinct de `Sequence`. Pas de timing implicite ni de boucle.
- Pistes/`TrackInfo` pour les conteneurs à pistes (`.heics`/`.avis`) : type de piste, description d’échantillon, synchronisation, éventuels échantillons non décodés à préserver pour le remux.
- Pas d’audio dans le modèle tant que heifer reste une bibliothèque d’images ; les pistes non image peuvent être ignorées ou préservées comme données brutes de remux.

### 4.5 Métadonnées

- `Metadata` : blocs bruts typés + vues typiques couramment utilisées. **Les blocs bruts sont toujours extraits et conservés** par les conteneurs, même sans la feature `metadata` ; le parsing vers les vues typiques et l’édition nécessitent `heifer-metadata`.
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
- `Decoded` (type public unique, pas d’alternative « DecodeResult ou types séparés ») : contenu (`Still(Image)`, `Sequence(Sequence)` ou `Collection(ImageCollection)`), `ColorInfo`, `HdrInfo` optionnel, `Metadata`, images auxiliaires, `ContainerInfo`, avertissements. `DecodeOptions`/`limits`/`control` sont aussi disponibles pour les fonctions `probe`, `preview`, `region` et `remux`.
- `Limits` : type partagé pour les plafonds mémoire/pixels/allocations, réutilisé par tous les codecs, décodage **et** encodage.
- `DecodeContext` (interne) emballe `Limits`, `DecodeControl` et les paramètres internes de threads ; `EncodeContext` fait de même pour l’encodage.

### 4.8 Options et contrôle de l’encodage

- `EncodeOptions` : codec, qualité/effort/vitesse, lossless, bit depth, format d’échantillon, chroma, bitrate, tuiles/grille, threads, progressif/entrelacé, animation (boucles, durées), couleur/ICC, HDR/gain map, alpha, profondeur, métadonnées à copier/retirer, marque de conteneur, options spécifiques au codec.
- `EncodeContext` : `Limits`, annulation coopérative, progression/diagnostics, threads ; même contrat que `DecodeContext`. L’encodage ne doit pas être le seul chemin sans plafonds mémoire ni annulation.
- Les options spécifiques à un codec doivent être ajoutables sans casser `EncodeOptions` : champs `non_exhaustive`, builders, ou sous-structures dédiées dans la façade.
- `Encoded` (type public unique, pas d’alternative `EncodeResult`/`Vec<u8>`/types séparés) : octets, `ContainerInfo` de sortie, avertissements ; prévoir un accesseur `into_bytes`/`as_bytes` pour le cas minimal. Les fonctions publiques d’encodage renvoient toujours `Encoded`.
- Les options ne doivent jamais exposer de types des crates codecs internes.

### 4.9 Erreurs, avertissements et features

- `Error` non exhaustif : données invalides, fichier tronqué, format non reconnu, feature non compilée avec indication de la feature à activer, limite dépassée, paramètre non supporté, allocation/mémoire impossible, erreur interne contrôlée.
- `Warning` / diagnostics non bloquants : blocs de métadonnées inconnus, propriétés ignorées, conversion couleur approximative, etc.
- `Result<T>` stable ; les messages d’aide (« activez `heic` ») sont dans l’affichage et ne dépendent pas de types internes.
- `FormatSupport` indique ce qui est compilé/activé dans cette build (décodage, encodage, features) ; `Capabilities` décrit ce que le format/codec choisit supporte (alpha, animation, HDR, gain map, profondeur, lossless, région, threads, etc.). Les deux types sont extensibles et ne dépendent pas des features pour exister.

## 5. Contrat interne des adaptateurs

Ce sont des traits **internes** dans `heifer-codec-api`, scellés, jamais exposés dans l’API publique. Les utilisateurs ne les implémentent pas ; toi tu peux les faire évoluer avec les crates internes tant que la façade reste stable.

Deux niveaux :

- `FormatAdapter` : un point d’entrée de format — un conteneur et la sélection de codec(s) qu’il accepte (HEIC = conteneur HEIF + HEVC, AVIF = conteneur HEIF + AV1, JPEG, PNG/APNG, WebP, TIFF, futur format). `heifer-heif` reste le conteneur partagé codec-agnostique ; `heifer-heic`/`heifer-avif` sont les entrées de format qui l’instancient avec leur codec.
- `ItemCodec` : un codec d’items pour les conteneurs qui stockent des payloads compressés (HEVC, AV1, futur VVC ; ou JPEG/WebP dans TIFF).

Les types publics (`Format`, `Capabilities`, `DecodeOptions`, `EncodeOptions`, `Decoded`, `Encoded`, `Image`, `Sequence`, `ContainerInfo`, `Error`, etc.) sont définis dans `heifer-core`. `heifer-codec-api` dépend de `heifer-core`, jamais de `heifer`.

```rust
pub trait FormatAdapter {
    fn format(&self) -> Format;
    fn capabilities(&self) -> Capabilities;

    // Décodage et encodage sont optionnels par défaut : un build encode-only
    // n'a pas à écrire de stubs decode, et inversement.
    fn decode(
        &self,
        input: &[u8],
        ctx: &DecodeContext,
        opts: &DecodeOptions,
    ) -> Result<Decoded> { Err(Error::Unsupported) }

    fn encode(
        &self,
        image: &Image,
        ctx: &EncodeContext,
        opts: &EncodeOptions,
    ) -> Result<Encoded> { Err(Error::Unsupported) }

    fn probe(&self, input: &[u8], ctx: &DecodeContext)
        -> Result<ContainerInfo> { Err(Error::Unsupported) }
    fn decode_sequence(&self, input: &[u8], ctx: &DecodeContext, opts: &DecodeOptions)
        -> Result<Sequence> { Err(Error::Unsupported) }
    fn encode_sequence(&self, seq: &Sequence, ctx: &EncodeContext, opts: &EncodeOptions)
        -> Result<Encoded> { Err(Error::Unsupported) }
    fn decode_preview(&self, input: &[u8], ctx: &DecodeContext, opts: &DecodeOptions)
        -> Result<Image> { Err(Error::Unsupported) }
    fn decode_region(&self, input: &[u8], region: Region, ctx: &DecodeContext, opts: &DecodeOptions)
        -> Result<Image> { Err(Error::Unsupported) }
    fn remux(&self, input: &[u8], ctx: &DecodeContext, opts: &RemuxOptions)
        -> Result<Vec<u8>> { Err(Error::Unsupported) }
}

pub trait ItemCodec {
    fn capabilities(&self) -> Capabilities;

    fn decode_item(
        &self,
        item: &ItemData,
        config: &ItemConfig,
        ctx: &DecodeContext,
        opts: &DecodeOptions,
    ) -> Result<Image>;

    fn encode_item(
        &self,
        image: &Image,
        ctx: &EncodeContext,
        opts: &EncodeOptions,
    ) -> Result<EncodedItem>;

    fn decode_item_sequence(&self, /* ... */) -> Result<Sequence> {
        Err(Error::Unsupported)
    }

    fn encode_item_sequence(&self, /* ... */) -> Result<EncodedItem> {
        Err(Error::Unsupported)
    }
}
```

Règles :
- `Capabilities` est un ensemble de drapeaux / données extensible, pas une série de `cfg` dans la façade.
- Toute méthode optionnelle a une implémentation par défaut `Err(Unsupported)` pour que l’ajout d’une capacité ne casse pas tous les adaptateurs, et pour que decode-only/encode-only compile sans stubs.
- `DecodeContext`/`EncodeContext` contiennent `Limits`, contrôle (annulation/progression), threads/allocations internes ; rien de tout ça n’est un type de codec. `probe` et `remux` reçoivent aussi un `DecodeContext` pour plafonner le parsing d’entrées non fiables.
- `heifer-heif` utilise `ItemCodecResolver` pour trouver le codec d’un item ; il ne connaît ni HEVC ni AV1.
- **La façade ne convertit pas les types publics** : ils viennent de `heifer-core` et sont ré-exportés tels quels. Seuls les adaptateurs convertissent leurs types internes de codec vers les types `heifer-core` à la frontière.
- La façade ne fait que : détecter le format, trouver l’adaptateur, appeler la méthode. Pour les entrées HEIF partagées (HEIC/AVIF), la détection doit sélectionner sans ambiguïté l’entrée adaptée (brand/codec) ; elle ne doit pas appeler au hasard un adaptateur qui ne gère pas le fichier.
- Ajouter un codec : nouveau crate codec + adaptateur + feature + une ligne de registre. Aucun autre fichier de la façade ne bouge.

## 6. Plateforme, 100 % safe Rust, sans C

Principes non négociables :
- `#![forbid(unsafe_code)]` dans tout le workspace, ou `unsafe_code = "forbid"` en lint workspace.
- Aucun C/C++, aucune liaison FFI, aucun build script qui compile du C, aucun assembleur inline.
- Aucun décodeur/encodeur externe dans les crates heifer : les codecs et la compression sont dans le workspace.
- Pas de `unsafe` indirect via une dépendance de codec : les crates codecs (ainsi que `core`, `codec-api`, `color`, `metadata`, `hdr`, `deflate`, `unci`) n’ont aucune dépendance externe.
- `heifer-image` est la seule porte externe optionnelle, et c’est un crate **en aval** : il dépend de `heifer` et de `image`, jamais l’inverse (pas de cycle, pas de feature `image` dans la façade). Si `image` ou ses dépendances contiennent de l’`unsafe` ou du C, ce n’est pas dans le périmètre « 100 % heifer » ; à documenter clairement.

Décisions plateforme validées pour la 2.0 :

| Sujet | Décision retenue |
|---|---|
| `no_std` + `alloc` | **Non** : pas de support `no_std`/`alloc` pour l’instant. La bibliothèque assume `std` (`wasm32-unknown-unknown` inclut `std`). On garde néanmoins `heifer-core` et les codecs sans I/O (`std::fs`, réseau, environnement) : le CLI gère les fichiers. |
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

La CI doit vérifier que l’architecture ne se dégrade pas :

- tester `[]`, `["heic"]`, `["avif"]`, `["heic", "avif"]`, chaque encodeur seul, les options `color`/`metadata`/`hdr`, `unci-compression`, `tiff-deflate`/`tiff-jpeg`/`tiff-webp`, et les combinaisons importantes ;
- vérifier que `features = ["avif"]` n’inclut pas `heifer-hevc-dec` ;
- vérifier qu’un build encodeur seul ne tire aucun `heifer-*-dec` du même codec ;
- vérifier que les crates codecs n’ont aucune dépendance externe ;
- vérifier que la façade avec `default = []` ne tire aucun conteneur ni codec ;
- mesurer temps de compilation et taille wasm par variante ;
- `cargo-semver-checks` sur `heifer` uniquement ;
- vérifier qu’aucun type interne n’apparaît dans les signatures publiques ;
- vérifier que la CLI, les tests et `heifer-js` utilisent des listes explicites ou `--all-features`, jamais une feature `full`/`all` de façade.

## 8. Stabilité de l’API et de l’architecture

Pour ne plus jamais avoir à refaire une rupture :

- **Seule la façade `heifer` est le contrat public.** `heifer-core` porte la définition des types ré-exportés par la façade, mais les crates internes sont épinglés en versions exactes, documentés comme internes et ne doivent pas être utilisés directement par les utilisateurs. Le suivi semver (`cargo-semver-checks` + tests de compilation) porte sur `heifer` et couvre ses ré-exports ; une rupture dans `heifer-core` qui apparaît dans `heifer` est donc une rupture de la façade.
- **Séparer `heifer-core` (types publics) de `heifer-codec-api` (traits internes).** `heifer-core` définit les types publics ; `heifer` les ré-exporte. `heifer-codec-api` dépend de `heifer-core` ; aucun crate interne ne dépend de `heifer`. Ainsi tu peux faire évoluer les traits internes sans toucher à l’API publique des utilisateurs.
- **`#[non_exhaustive]` partout où ça peut grandir** : `Format`, `EncodeCodec`, `Error`, `DecodeOptions`, `EncodeOptions`, types de métadonnées, de séquence, de couleur, capabilities.
- **Aucun type de crate interne dans l’API publique de `heifer`.** Pas de `heifer_hevc_dec::Image`, pas de type de codec dans `EncodeOptions`. Les adaptateurs convertissent les types internes de codec vers les types `heifer-core` aux frontières ; la façade ne fait que ré-exporter et dispatcher.
- **Options par builder** ou champs dans des structs `#[non_exhaustive]`, pour ajouter des réglages sans casser les appels existants.
- **La surface publique ne dépend pas des features** : les fonctions et types publics existent toujours ; seules les implémentations enregistrées changent. Un codec non compilé renvoie une erreur explicite.
- **Ajouter un codec = ajouter une feature + un crate + une variante non exhaustive**, jamais modifier une signature existante.
- **Pas de `full`/`all` dans la façade.** Pas de feature qui grandit toute seule.
- **Traits d’extension scellés** : si un jour tu exposes des traits publics, ils doivent être sealed pour ne pas devenir un contrat involontaire.
- **`cargo-semver-checks` sur `heifer` uniquement**, et tests de compilation pour chaque combinaison de features importante.
- **Crates internes** : ils peuvent être publiés sur crates.io pour les besoins de Cargo, mais leur API n’est pas un contrat public ; versions exactes dans la façade.

## 9. Ce qu’il faut réécrire, par ordre de priorité

1. **Figer le modèle de données public et les traits internes**  
   Définir les types de la section 4, les règles `non_exhaustive`/builders, et les traits `FormatAdapter`/`ItemCodec` de la section 5. C’est ce qui évite les ruptures futures.

2. **Découper la façade `heifer`**  
   Sortir `heif.rs`, `icc.rs`, `color.rs`, `sequence.rs`, `metadata` et le dispatch de codecs. Laisser `heifer` avec l’API publique, les options, les erreurs et la table d’adaptateurs. C’est le plus gros chantier et le plus rentable.

3. **Extraire `heifer-heif` et les adaptateurs `heifer-heic` / `heifer-avif`**  
   Le conteneur HEIF devient totalement codec-agnostique. C’est ce qui rend les futurs codecs indolores.

4. **Créer les crates `-common` pour HEVC, AV1 et WebP**  
   Déplacer les modules partagés hors des décodeurs, puis supprimer `heifer-hevc-enc → heifer-hevc-dec`, `heifer-av1-enc → heifer-av1-dec`, `heifer-webp-enc → heifer-webp-dec`. Objectif : un build encode-only ne compile aucun décodeur complet.

5. **Rendre `heifer-tiff` modulaire**  
   Features `deflate`, `jpeg`, `webp` optionnelles ; `decode` et `encode` séparés. Idem pour `heifer-png` et `heifer-jpeg`.

6. **Nettoyer la compression**  
   Remplacer `miniz_oxide` par `heifer-deflate` dans `unci` avant la 2.0. Ne pas embarquer `brotli-decompressor` dans la 2.0 : le support `brot` n’est pas livré en 2.0 et sera ajouté après la 2.0 avec `heifer-brotli` et la feature additive `unci-brotli` (décision de la section 3.2). Aucun décodeur externe dans les crates heifer.

7. **Extraire `heifer-color`, `heifer-metadata`, `heifer-hdr`, `heifer-image`**  
   `heifer-core` conserve toujours les données natives (plans, métadonnées brutes, `ColorInfo`/`HdrInfo` bruts) pour que le décodage ne perde rien. `heifer-color` (features `color`) porte ICC/CICP, espaces et conversions ; `heifer-metadata` (feature `metadata`) porte le parsing/édition typés ; `heifer-hdr` (feature `hdr`, dépend de `color`) porte PQ/HLG, tone mapping et gain maps. Un décodeur minimal avec seulement son codec reste donc compilable, et la conversion couleur exige `color` avec un message d’erreur explicite. `heifer-image` est un crate en aval dépendant de `heifer` + `image`, pas une dépendance de la façade.

8. **Ne pas réécrire les codecs eux-mêmes.**  
   Les internes HEVC/AV1/WebP/JPEG/PNG/TIFF sont déjà isolés et purs. Le travail utile est aux frontières, pas dans les algorithmes.

## 10. Ordre réaliste

- **1.13** : retirer seulement `jpeg` des défauts, documenter les builds minimaux, publier les temps de compilation et tailles de binaire. Ne pas casser les défauts historiques.
- **1.x avant la 2.0** : préparer les refactors internes sans changer l’API publique — introduire les traits internes, extraire `heifer-heif`/`heifer-color`/etc., remplacer `miniz_oxide`, rendre les dépendances TIFF/PNG/JPEG optionnelles quand c’est compatible.
- **2.0** : modèle de features avec `default = []`, façade thin, modèle de données public complet, API publique toujours présente indépendamment des features, adaptateurs `heic`/`avif`, suppression des dépendances externes des builds par défaut, pas de `full` magique, pas de décodeur externe.
- **Après 2.0** : chaque nouveau codec suit le même chemin : crate codec → crate adaptateur → une feature → une ligne de registre. Ajouts autorisés : `heifer-brotli`, nouveaux codecs, nouvelles capacités/features additives.

Le résultat cible :

- `heifer` avec `default = []` : **0 dépendance externe**, uniquement `heifer-core` et `heifer-codec-api` (aucun conteneur, aucun codec) ;
- `heifer` avec `features = ["heic"]` ou `features = ["avif"]` : **0 dépendance externe**, uniquement les crates internes du codec choisi ;
- `heifer` AVIF seul n’inclut jamais `heifer-hevc-dec` ni aucun code HEVC ;
- un build encode-only ne compile plus les décodeurs ;
- ajouter un codec ne touche ni la façade publique ni les fichiers `encode.rs`/`sequence.rs`/`heif.rs` ;
- aucune feature fourre-tout ne tire de codec non demandé ;
- seules des **ajouts additifs** sont possibles après la 2.0 : nouvelles variantes `non_exhaustive`, nouvelles features, nouveaux adaptateurs.
