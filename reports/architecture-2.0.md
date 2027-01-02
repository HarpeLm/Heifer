# Architecture 2.0 de heifer

Version validée le 2 janvier 2027. Elle remplace les précédentes, ainsi que la partie « visé pour la 2.0 » de `plan-standard-crates-io.md`.

## 1. Le but

**Un projet choisit ses codecs un par un et ne reçoit rien d’autre.**

- Rien n’est activé par défaut.
- Chaque codec, actuel ou futur, se prend en lecture, en écriture ou les deux.
- Aucun codec n’en active un autre : AVIF ne tire jamais HEVC.
- `heifer` reste le crate principal, le seul que les projets installent.
- 100 % Rust sans `unsafe`, sans C, sans dépendance externe.

## 2. Ce qui ne va pas en 1.13

| Problème | Conséquence |
|---|---|
| Les encodeurs AVIF, WebP, TIFF et PNG activent `encoder`, donc HEVC | HEVC embarqué pour rien, y compris dans `heifer-js/avif` |
| HEIC, AVIF et l’encodeur HEIC sont activés par défaut | trop lourd pour qui veut un seul format |
| PNG, JPEG et TIFF compilent toujours lecture et écriture | pas de build en lecture seule ou en écriture seule |
| TIFF tire toujours JPEG, WebP et Deflate | même pour un TIFF non compressé |
| Le code HEIF est toujours compilé | même pour un PNG seul |
| `heif.rs` fait 5 000 lignes et les `cfg` sont éparpillés | chaque codec ajouté touche beaucoup de fichiers |
| `no_hevc.rs` recopie les types du décodeur HEVC | AVIF dépend de la forme de HEVC |
| 89 fonctions `decode*` | une par combinaison de source, zone, couleur et options |
| `Error` contient les erreurs des crates de codec, sous `cfg` | l’API change selon les features |

Mesures sur la 1.13.0 (macOS arm64, `opt-level = 3`, LTO, symboles retirés ; wasm avant `wasm-opt`) :

| Build | Taille | Sans HEVC |
|---|---:|---:|
| décodage `webp` / `png` / `tiff` | 0,77 / 0,80 / 1,03 Mo | |
| décodage `heic` | 1,94 Mo | |
| décodage `avif` | 2,73 Mo | |
| décodage de tous les formats | 4,85 Mo | |
| `avif-encoder` | 2,95 Mo | **1,51 Mo** |
| wasm `heifer-js/avif` | 3,89 Mo | **1,59 Mo** |
| le même en gzip | 1,17 Mo | **0,51 Mo** |

## 3. Les crates

```text
heifer                      crate principal
├── heifer-core             Image, limites, annulation, progression
├── heifer-isobmff          boîtes des fichiers HEIF, aucun codec
├── heifer-hevc-dec / -enc  HEIC
├── heifer-av1-dec  / -enc  AVIF
├── heifer-webp-dec / -enc  WebP
├── heifer-png              lecture et écriture, séparées par features
├── heifer-jpeg             lecture et écriture, séparées par features
├── heifer-tiff             lecture et écriture, compressions au choix
└── heifer-deflate          pour PNG, et au choix pour TIFF et unci

au-dessus de heifer :
heifer-image                lien avec le crate `image`
heifer-cli, npm/            outil en ligne de commande, heifer-js
```

Soit 15 crates : les 14 actuels et `heifer-image`.

Règles :

- aucun crate ne dépend de `heifer`, sauf ceux du dessus ;
- les crates de codec et de format restent publiés et utilisables seuls ;
- leurs modules ouverts seulement pour l’encodeur sont marqués hors contrat ;
- versions exactes (`=x.y.z`) entre crates, et un crate n’avance que s’il change.

## 4. L’intérieur de `heifer`

```text
crates/heifer/src/
├── lib.rs          API publique
├── format.rs       reconnaît le format, nomme la feature manquante
├── error.rs
├── open.rs         le fichier ouvert (section 6)
├── picture.rs      images YCbCr natives et conversion en RGB, internes
├── heif/           la boîte HEIF, commune à HEIC et AVIF
│   ├── items, grilles, alpha, séquences, lecture partielle
│   └── hevc.rs  av1.rs  jpeg.rs  unci.rs
├── encode/         un fichier par codec
├── webp.rs  png.rs  tiff.rs  jpeg.rs
├── color/          ICC, primaires, gamuts
├── metadata/       EXIF, XMP, IPTC
├── hdr/            PQ/HLG, gain maps
└── viewer.rs
```

- **HEIF est la boîte, HEVC et AV1 sont les codecs** : HEIC = HEIF + HEVC, AVIF = HEIF + AV1. Un seul lecteur suffit, et il le faut : un HEIC de Fujifilm contient une miniature JPEG, et un fichier `mif1` ne dit son codec que dans `meta`.
- **Les `cfg` d’un codec restent dans son fichier** et dans la branche qui l’appelle.
- **Le codec est choisi par un `match`**, pas par une table `dyn` : le code jamais appelé disparaît du binaire.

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

- **`picture.rs` remplace `no_hevc.rs`.** Le décodeur HEVC y dépose ses plans sans les copier. Ses types ne peuvent pas aller dans `heifer-core` : ils ont des méthodes publiques qui prennent un `Sps`, et les déplacer casserait `heifer-hevc-dec`.

## 5. Les features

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

# Écriture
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

# Interne : le dossier heif/
_heif = ["dep:heifer-isobmff"]
```

| Je veux | J’écris |
|---|---|
| lire des AVIF, sans HEVC | `features = ["avif"]` |
| écrire des AVIF, sans HEVC | `features = ["avif-encoder"]` |
| lire des HEIC seulement | `features = ["heic"]` |
| des photos d’iPhone aux bonnes couleurs | `features = ["heic", "color"]` |
| lire aussi les miniatures Fujifilm | `features = ["heic", "jpeg"]` |
| convertir des HEIC en AVIF | `features = ["heic", "avif-encoder"]` |
| écrire des WebP, rien d’autre | `features = ["webp-encoder"]` |

Règles :

- un nouveau codec a son crate et ses deux features ; il ne rejoint jamais une feature existante ;
- pas de feature `full` ni `all` ;
- les fonctions publiques existent quelles que soient les features ; sans le bon codec, l’erreur dit laquelle activer ;
- `to_rgba8()` marche toujours. Sans `color`, les couleurs ne sont pas converties : une photo Display P3 d’iPhone paraît un peu terne si on l’affiche comme du sRGB. Le README doit le dire.

Limites :

- **Cargo additionne les features.** Si une autre dépendance active `heifer/heic`, HEVC revient. Un projet le vérifie avec `cargo tree -i heifer-hevc-dec`.
- **PNG a toujours besoin de `heifer-deflate`** : tous les PNG sont compressés ainsi.
- **Un encodeur HEIC, AVIF ou WebP compile le décodeur de son propre codec**, car il reconstruit l’image comme lui. Il n’en tire aucun autre.
- `cargo add heifer` seul ne lit rien : le README commence donc par `cargo add heifer --features heic`.

## 6. L’API

### Lire : un fichier ouvert

```rust
let image = heifer::decode(&bytes)?;          // le cas simple, comme aujourd'hui

let mut file = heifer::open(&bytes)?;         // octets en mémoire, sans copie
let mut file = heifer::open_reader(reader)?;  // Read + Seek, lit seulement le nécessaire

file.info()?;            // sans décoder
file.image()?;           // l'image entière
file.region(zone)?;      // seulement les tuiles utiles
file.thumbnail()?;
file.frames()?;          // itérateur, une image à la fois, vues stéréo comprises
file.metadata()?;
```

Options, couleur de sortie, limites et annulation se donnent à l’ouverture. Cela remplace les fonctions `decode_*`. `heifer_tiff::Decoder` marche déjà ainsi, et `reader.rs` sait déjà ne lire que les octets utiles.

Les noms et signatures exacts seront fixés par le prototype (étape 6).

### Ce qu’on garde

- **`Image<S>`** : RGBA entrelacé, en `u8` ou `u16`. Le recadrage, la rotation, les encodeurs et la couleur sont écrits pour elle.
- **`encode(...)` renvoie un `Vec<u8>`.**
- `DecodeControl`, `Viewer`, et les types de métadonnées, HDR et séquence actuels.

### Ce qui change

- **Le codec est toujours donné** : `EncodeOptions::new(EncodeCodec::Av1)`. HEVC par défaut échouerait dans un build AVIF seul.
- **`Error` ne dépend plus des features** : ni `cfg`, ni erreur d’un crate de codec. Une variante nomme la feature manquante.
- **Aucun type de `heifer-isobmff` dans l’API** : `heifer` tout seul ne compile pas ce crate. Qui veut `HeifFile` utilise `heifer-isobmff`.
- **`#[non_exhaustive]`** sur ce qui peut grandir.

### Écarté de la 2.0

Plans YCbCr natifs en sortie, `f32`, palettes, `Capabilities`, liste d’avertissements, type `Encoded`, collections : personne ne les demande. Le fichier ouvert permettra de les ajouter plus tard par de nouvelles méthodes, sans rupture.

## 7. Décisions techniques

| Sujet | Décision |
|---|---|
| `unsafe`, C, assembleur, SIMD explicite | non |
| Dépendances externes | aucune dans `heifer` et les codecs ; `image` et `png` restent dans `heifer-cli` |
| Brotli dans `unci` | retiré en 2.0, revient avec `heifer-brotli` |
| Threads | `std::thread`, séquentiel en wasm |
| `no_std`, WASI, GPU, plugins dynamiques | non |
| Décodage progressif | pas en 2.0 |
| MSRV | 1.88, édition 2024 |
| Crates `-common` | pas pour la 2.0 ; HEVC jamais, WebP et AV1 si le temps de compilation le justifie |

## 8. Les étapes

Pas de version 1.14 : la prochaine version est la 2.0, quand elle est prête. Le travail se fait directement sur `main`, qui peut donc casser l’API 1.x. S’il faut corriger une faille d’ici là, une 1.13.x part du tag `v1.13.0`, sans le reste.

À faire dans l’ordre. Chaque étape laisse `main` compilable et testé.

- [x] **Étape 1. Retirer `miniz_oxide`.** `heifer-deflate` lit les items `unci` compressés. Fait le 2 janvier 2027.

- [x] **Étape 2. Poser le garde-fou.** `scripts/feature-crates.sh` active chaque feature seule, et la CI compare les crates obtenus à `scripts/feature-crates.txt`. La liste décrit pour l’instant la 1.13, HEVC compris. Fait le 2 janvier 2027.
  *Fini quand :* ajouter une dépendance de codec en trop fait échouer la CI.

- [x] **Étape 3. Séparer les codecs.** `default = []`, encodeurs sans HEVC, `heic-encoder` à la place de `encoder`, Brotli retiré. `main` passe en version 2.0 pour que le contrôle semver accepte les ruptures. Fait le 2 janvier 2027.
  *Fini quand :* la liste du garde-fou ne contient plus HEVC que pour `heic` et `heic-encoder`.

- [x] **Étape 4. Ranger `heifer` en dossiers.** Fait le 2 janvier 2027.
  1. déplacer les fichiers vers `heif/`, `color/`, `metadata/` et `hdr/`, sans changer le code ;
  2. regrouper les `cfg` dans un fichier par codec ;
  3. créer `picture.rs` et supprimer `no_hevc.rs` ;
  4. ajouter les features `_heif`, `color`, `metadata` et `hdr`.

  *Fini quand :* les pixels sont identiques sur le corpus et la vitesse n’a pas baissé.

- [ ] **Étape 5. Séparer lecture et écriture dans PNG, JPEG et TIFF.** Features `decode` et `encode`, plus `deflate`, `jpeg` et `webp` pour TIFF. Utilisés seuls, ces crates gardent tout par défaut, donc restent en 1.x. `heifer_deflate::copy` passe dans `heifer-core`, car LZMA et Zstandard en ont besoin. Brancher aussi `heifer-jpeg` comme format complet de `heifer` : la 1.13 ne lit que les miniatures JPEG.
  *Fini quand :* chaque moitié compile et passe ses tests seule.

- [ ] **Étape 6. Ajouter `open()`.** Prototype sur HEIF et TIFF, mesure de la vitesse, de la mémoire et de la taille, puis les autres formats. Les anciennes fonctions restent le temps de comparer les résultats.
  *Fini quand :* tout ce que font les fonctions `decode_*` est possible avec `open()`, sans être plus lent.

- [ ] **Étape 7. Nettoyer l’API.** Retirer les anciennes fonctions, rendre le codec obligatoire dans `EncodeOptions`, refaire `Error`, sortir les types de `heifer-isobmff`, déplacer `image` dans `heifer-image`.
  *Fini quand :* l’API est la même avec et sans features.

- [ ] **Étape 8. Préparer la sortie.** Guide de migration de la 1.13 à la 2.0, README, `heifer-cli`, `heifer-js`, tailles mesurées par feature.

- [ ] **Étape 9. Publier une `2.0.0-beta.1`** et la faire essayer par quelques projets qui utilisent déjà `heifer`. Cargo ne l’installe que si on la demande.

- [ ] **Étape 10. Sortir la 2.0.0**, après le fuzzing et les retours de la bêta.

Ensuite : `heifer-brotli`, nouveaux codecs, crates `-common` pour WebP et AV1 si utile.

## 9. Ce qui casse pour les utilisateurs

| En 1.13 | En 2.0 |
|---|---|
| `heifer = "1"` lit HEIC et AVIF, écrit HEIC | `features = ["heic", "avif", "heic-encoder"]` |
| `encoder` | `heic-encoder` |
| `avif-encoder` donne aussi HEIC et la lecture AVIF | ajouter `heic`, `heic-encoder` ou `avif` |
| `webp-encoder`, `png-encoder`, `tiff-encoder` donnent aussi la lecture | ajouter `webp`, `png` ou `tiff` |
| `decode_srgb_*`, `decode_to_icc` marchent toujours | activer `color` |
| `decode_reader_*`, `*_with_options`, `*_with_control` | `open()` ou `open_reader()` |
| `EncodeOptions::new()` | `EncodeOptions::new(codec)` |
| `Error::Hevc`, `Error::Av1`, etc. | variantes communes |
| `heifer::HeifFile` | `heifer_isobmff::HeifFile` |
| feature `image` | crate `heifer-image` |
| items `unci` en Brotli | non lus jusqu’à `heifer-brotli` |
