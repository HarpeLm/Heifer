# Expériences de performance — Décodage AVIF (`heifer-av1-dec` & `color.rs`)

Rapport compilé à partir de la campagne A/B entrelacée menée dans `.claude/worktrees/avif-perf/` (base `d90c989`, `#![forbid(unsafe_code)]`, Rust stable sur Apple Silicon 10 cœurs) et des mesures locales sur `main`.

## Méthode & seuil de bruit

- **Protocole A/B** : `perf.py measure` (5 rounds en 1 thread, 20 paires en 10 threads, exécution alternée `base` / `cand` avec vérification bit-à-bit).
- **Plancher de bruit mesuré (`A/A` `base` vs `base`)** :
  - **1T** : `±0.55 %` (`photo` ~`32.8–33.4 ms`, `graphics` ~`6.1–6.3 ms`, `photo12` ~`128.8–130.8 ms`)
  - **10T** : `±2.0 %` (`photo` ~`10.2–10.8 ms`, `graphics` ~`3.7–3.8 ms`, `photo12` ~`41.3–42.6 ms`)
- **Critère de gain retenu** : amélioration reproductible sur un second run de confirmation (`quiet True`, faible charge machine), `5/5` paires en 1T ou `>= 14/20` en 10T, sans régression hors bruit.

---

## Top des pistes prometteuses (gains confirmés)

| Rang | Piste / Patch | Fichier(s) | Gain 1T mesuré | Gain 10T mesuré | Statut |
|---:|---|---|---|---|---|
| 1 | **`entropy-01+02+03+04`** (`refill` cold tail, écriture `levels` & `nonzero` sans branche, `adapt` par masque, `LEVEL_STRIDE = 64`) | `crates/heifer-av1-dec/src/decode.rs`, `symbol.rs` | **`photo` -3.87%** (`32.47 → 31.21 ms`, 5/5)<br>**`photo12` -2.22%** (`128.76 → 125.91 ms`, 5/5) | **`photo` -4.53%** (`10.24 → 9.78 ms`, 17/20)<br>**`graphics` -3.34%** (18/20)<br>**`photo12` -1.76%** (11/20) | **Prometteuse / Conservée** (`wt/entropy`, `results/entropy-04.patch`) |
| 2 | **`color-01`** (chemin rapide `i16` pour `full_range` à la profondeur cible dans `planes_to_rgba_into_with_scratch`) | `crates/heifer/src/color.rs` | **`graphics` -2.19%** (5/5)<br>**`photo12` -1.22%** (`129.83 → 128.24 ms`, 5/5)<br>**`xiaomi` -1.01%** (5/5) | **`photo` -1.60%** (11/20)<br>**`photo12` -2.14%** (14/20)<br>**`xiaomi` -1.70%** (19/20) | **Prometteuse / Conservée** (`wt/color`) |
| 3 | **`deblock-03`** (niveaux de filtre uniformes précalculés par image + regroupement de runs le long d’une arête) | `crates/heifer-av1-dec/src/decode/filter.rs` | **`photo` -0.95%** (5/5)<br>**`graphics` -0.92%** (5/5)<br>**`photo12` -0.39%** (4/5) | **`photo` -3.84%** (`10.37 → 9.97 ms`, 15/20)<br>**`graphics` -1.64%** (15/20)<br>**`photo12` -1.49%** (11/20) | **Prometteuse / Conservée** (`wt/deblock`) |
| 4 | **`cdef-lr-02`** (`cdef_rows` : `abs_diff` non signé, `saturating_sub`, clamp signé) | `crates/heifer-av1-dec/src/decode/filter.rs` | **`graphics` -3.23% à -6.48%** (5/5)<br>**`Summer_in_Tomsk` -0.96% à -1.29%** | **`graphics` -2.68%** (12/20)<br>**`Summer_in_Tomsk` -1.48% à -1.92%** (15/20) | **Prometteuse / Conservée** (`results/cdef-lr-02.patch`) |
| 5 | **`cdef-lr-05`** (Loop Restoration : buffers réutilisés entre unités + écriture directe dans la bande) | `crates/heifer-av1-dec/src/decode/filter.rs` | **`fox` -4.31% à -4.36%** (5/5)<br>**`Summer_in_Tomsk` -0.70% à -1.22%** (5/5) | **`fox` -0.84% à -1.05%** (16/20)<br>**`Summer_in_Tomsk` -1.23% à -1.98%** (17/20) | **Prometteuse (images avec LR)** (`wt/cdef-lr`) |
| 6 | **`transform-02`** (buffer pile `[[0; 4]; 16]` pour `w.max(h) <= 16` + `.max(lo).min(hi)` dans `inverse_2d_into` / `hd`) | `crates/heifer-av1-dec/src/transform.rs` | **`photo` -1.56%** (`32.53 → 32.02 ms`, 5/5)<br>**`photo12` -0.51%** (5/5) | **`photo` -2.32%** (11/20)<br>**`graphics` -1.74%** (12/20) | **Prometteuse / Conservée** (`wt/transform`) |
| 7 | **`pipeline-04`** (pré-déblocage intérieur des tuiles `deblock_inside` pendant le décodage des tuiles) | `crates/heifer-av1-dec/src/decode.rs`, `filter.rs` | Neutre (`0.00%`) | **`graphics` -2.89%** (13/20)<br>**`photo12` -2.16%** (`51.40 → 50.29 ms`, 15/20) | **Prometteuse en multi-thread** (`wt/pipeline`) |

---

## Tableau complet des 30 pistes testées

### A. Campagne `.claude/worktrees/avif-perf/` (A/B entrelacé)

| # | Expérience | Description | 1T `photo` | 1T `photo12` | 10T `photo` | 10T `photo12` | Verdict |
|---:|---|---|---:|---:|---:|---:|---|
| 1 | `base2` (`215854`, `220331`) | Contrôle bruit `A/A` (`base` vs `base`) | -0.55%..+0.30% | -0.15%..-0.02% | -1.23%..-0.48% | +0.67%..+0.84% | Référence bruit |
| 2 | `entropy-01` (`221452`) | Chemin lent `refill` isolé (`#[cold]`) | -0.75% (4/5) | -0.71% (5/5) | -1.39% (11/20) | -0.24% (10/20) | Conservée |
| 3 | `entropy-02` (`222458`) | Recherche CDF sans branche pour `L <= 5` (vs `entropy-01`) | +0.79% | +0.99% | -0.95% | +0.83% | Neutre / Annulée |
| 4 | `entropy-03` (`223536`) | Écriture des niveaux sans branche (vs `entropy-01`) | -0.54% | -0.05% | -1.21% | -0.30% | Conservée (base pour `-04`) |
| 5 | `entropy-04` (`224425`, `071918`) | `adapt` par masque + combo `entropy-01..04` | **-3.87%** (5/5) | **-2.22%** (5/5) | **-4.53%** (17/20) | **-1.76%** (11/20) | **Conservée (top gain)** |
| 6 | `color-01` (`221403`, `221913`) | Voies 16-bit (`i16`) quand `full_range` à profondeur cible | **-0.53%** (5/5) | **-1.22%** (5/5) | **-1.60%** (11/20) | **-2.14%** (14/20) | **Conservée** |
| 7 | `color-02` (`222556`) | `row_terms` en une seule passe (vs `color-01`) | -0.35% | -0.38% | -0.46% | +2.18% | Annulée (10T `photo12` régresse) |
| 8 | `color-03` (`224343`, `224731`) | Boucle 4:4:4 fusionnée (vs `color-01`) | -0.27%..+0.09% | -0.26%..-0.32% | +0.28%..+0.76% | -0.80%..+0.32% | Gain marginal 1T, neutre 10T |
| 9 | `deblock-00` (`220855`) | Prototype WIP complet sur `deblock` | -0.09% | +0.41% | -1.08% | -0.30% | Annulée (dans le bruit) |
| 10 | `deblock-01` (`223716`, `223757`) | Raccourci niveau constant WIP | -0.12%..+0.30% | +0.06%..+0.28% | +0.20%..+1.63% | +0.20%..+0.99% | Annulée |
| 11 | `deblock-02` (`224019`) | Chargement partiel WIP | +0.33% | +0.14% | +3.19% | -0.76% | Annulée |
| 12 | `deblock-03` (`225042`, `072119`) | Niveaux uniformes précalculés par image + runs | **-0.95%** (5/5) | **-0.39%** (4/5) | **-3.84%** (15/20) | **-1.49%** (11/20) | **Conservée** |
| 13 | `deblock-04` (`055654`, `072039`) | Vectorisation `i16` + fusion arêtes horizontales (vs `deblock-03`) | **+6.80%** (0/5) | **+8.30%** (0/5) | **+4.18%** | **+3.20%** | **Annulée (forte régression)** |
| 14 | `cdef-lr-01` (`221719`) | LR : file de jobs unique pour les 3 plans | +0.42% | +0.11% | -2.95% (14/20) | +0.99% | Gain 10T sur petits fichiers/LR |
| 15 | `cdef-lr-02` (`222238`, `222917`) | `cdef_rows` : `abs` non signé, `saturating_sub`, clamp signé | **-0.52%..-0.68%** | +0.17%..+0.31% | -0.43%..+0.17% | -0.70%..-0.42% | **Conservée (`-6.5%` 1T `graphics`, `-1.9%` `Tomsk`)** |
| 16 | `cdef-lr-03` (`223119`) | LR : filtrage des unités en tuiles de 64 de large | +0.07% | -0.06% | +0.76% | +0.02% | Annulée (régresse sur `Tomsk`/`fox`) |
| 17 | `cdef-lr-04` (`224201`) | CDEF en place (fenêtre d’une ligne de blocs au lieu de `clone`) | +0.10% | +0.41% | +0.72% | **-2.63%** (12/20) | À creuser (`10T photo12` -2.63%) |
| 18 | `cdef-lr-05` (`224624`, `071630`) | LR : réutilisation buffers entre unités + écriture dans bande | +0.02% (Tomsk -0.70%) | -0.09%..+1.65% | +2.08%..+3.91% | +0.20%..+1.47% | **Conservée pour images LR** (`fox` -4.3%, `Tomsk` -2.0% 10T) |
| 19 | `transform-01` (`221814`) | Suppression de l’aller-retour `residual` | +2.37% (0/5) | **+9.75%** (0/5) | -0.51% | +1.56% | **Annulée (forte régression)** |
| 20 | `transform-02` (`222734`, `223838`) | Pile `16` lignes pour `w.max(h) <= 16` + `.max().min()` | **-1.56%** (5/5) | **-0.51%** (5/5) | **-2.32%** (11/20) | -0.01% | **Conservée** |
| 21 | `transform-03` (`222416`) | Variantes transformée 1D/2D (`transform-03`) | +1.59% (0/5) | +5.83% (0/5) | +3.08% | +3.96% | **Annulée (régression)** |
| 22 | `transform-03b` (`224826`) | Variante `transform-03b` | +1.95% (0/5) | +2.58% (0/5) | -1.25% | +2.41% | **Annulée (régression)** |
| 23 | `transform-04` (`223210`) | Variante `transform-04` | +0.04% | +1.87% (0/5) | -0.27% | +0.23% | Annulée |
| 24 | `transform-06` (`223442`) | Variante `transform-06` | +0.55% | +0.28% | -2.33% | +0.68% | Annulée |
| 25 | `pipeline-01..03` (`223302`, `223618`, `223937`) | Ordonnancement / parallélisme pipeline (`01`, `02`, `03`) | -1.18%..-0.66% | -0.61%..+0.92% | -1.95%..+1.13% | **-3.29%** (`-02`)..+2.17% | Mixte (`-02` prometteur en 10T) |
| 26 | `pipeline-04` (`224918`) | Pré-déblocage intérieur des tuiles (`deblock_inside`) | +0.11% | 0.00% | -0.36% | **-2.16%** (15/20) | **Conservée (10T)** |
| 27 | `pipeline-05` (`005149`, `071958`) | Variante `pipeline-05` (non confirmée au re-test calme) | +0.27% | +0.36% | +2.56% | -0.03% | Annulée (bruit au 1er run) |
| 28 | `predict-01..02` (`223343`, `032546`) | Copie élargie des bords + `fill_block` à largeur constante | -1.76%..+0.24% | +0.19%..+0.28% | +1.11%..+2.53% | +0.10%..+0.89% | Annulée (`predict-02` à re-tester au calme, charge 32.3) |

### B. Expériences directes sur `main` (session locale)

| # | Expérience | Fichier | Effet mesuré | Verdict |
|---:|---|---|---|---|
| 29 | Regroupement `restore()` 3 plans → 1 `run()` + dispatch `AtomicUsize` + chargement paresseux `filter_edge` (`H == 7`) + écriture `write_lo..write_hi` + fast-path `deblock_edge` | `crates/heifer-av1-dec/src/decode/filter.rs` | `10T photo12` : médiane `42.6 → 42.0–43.6 ms` ; `1T photo12` : `140.2 → 133.5 ms` | **Conservée localement** (tests & clippy 100 % verts) |
| 30 | Pré-slicing `try_into()` dans `LevelReader::read`, bit-reversal `t.swap` in-place dans `dct()`, `around` sur 1 thread | `decode.rs`, `transform.rs`, `filter.rs` | `1T photo12` : `133.5 → 135.6 ms` / `138.7 ms` ; `10T` : `42.0 → 43.2 ms` | **Annulée (régression)** |

---

## Enseignements clés pour la suite

1. **Où sont les gains prouvés et cumulables** :
   En combinant les 5 meilleures pistes confirmées (`entropy-04` + `color-01` + `deblock-03` + `cdef-lr-02`/`05` + `transform-02` + `pipeline-04`), on vise environ **-6 à -9 %** en 1T et **-8 à -12 %** en 10T, soit `photo12` autour de **~36–38 ms** en 10T (contre ~42–43 ms aujourd’hui et ~64 ms pour `imgalifier-avif`/`rav1d`).
2. **Ce qui ne marche pas sous `#![forbid(unsafe_code)]`** :
   - Tenter de forcer du `[i16; 8]` dans `filter_edge` (`deblock-04`, **+6.8 à +8.3 %** de régression) ou supprimer `residual` dans `inverse_2d_into` (`transform-01`, **+9.75 %**) casse l’auto-vectorisation LLVM / augmente les spills.
   - `t.swap` in-place dans `dct` ou `try_into().unwrap()` dans `LevelReader::read` ajoute des dépendances de données ou des checks inutiles.
3. **Prochaine étape recommandée** :
   Appliquer et valider en cumulé sur `main` les diffs propres des worktrees gagnants (`wt/entropy` + `results/entropy-04.patch`, `wt/color`, `wt/deblock`, `results/cdef-lr-02.patch` + `wt/cdef-lr`, `wt/transform`, `wt/pipeline`) en un commit par fichier conformément aux règles du dépôt.

---

## Campagne de décembre 2026 : séquences et comparaison avec dav1d (branche `perf/av1-inter`)

Base `fe2be1a`, Apple M5 (4 cœurs performance + 6 efficacité), dav1d 1.5.5 avec son assembleur NEON. Chaque étape est identique au bit près à dav1d sur 60 flux (8, 10 et 12 bits, 4:0:0 à 4:4:4, grain, super-résolution, changement de taille, tuiles) à 1, 4 et 10 threads. La machine étant partagée, les étapes ont été jugées en cycles et en instructions à 1 thread, puis en temps minimal ou apparié à plusieurs threads.

### Résultat

Millions de cycles pour 6 décodages de chaque photo et de chaque clip, démarrage compris, à 1 thread ; temps minimal à 4 et 10 threads. `h/d` : heifer rapporté à dav1d (moins de 1 : heifer devant).

| Flux | Base | Maintenant | dav1d | `h/d` 1T (temps) | `h/d` 4T | `h/d` 10T |
|---|---:|---:|---:|---:|---:|---:|
| Photo 2 Mpx, q40 | 206 | 194 | 177 | 1,12 | 0,85 | 0,87 |
| Photo 2 Mpx, q20 | 342 | 334 | 325 | 1,03 | 0,89 | 0,85 |
| Photo 2 Mpx, q6 | 523 | 520 | 540 | 0,95 | 0,86 | 0,85 |
| Photo 4:4:4 | 384 | 374 | 352 | 1,06 | 0,86 | 0,85 |
| Photo 10 bits | 407 | 393 | 340 | 1,15 | 0,89 | 0,88 |
| Image de synthèse 720p | 45 à 55 | 53 à 55 | 41 à 45 | 1,09 | 1,04 | 0,99 |
| Image de synthèse 4:4:4 | 63 à 72 | 70 à 73 | 60 à 62 | 1,05 | 1,03 | 1,02 |
| Photo 12 Mpx | 864 | 777 | 731 | 1,09 | 0,93 | 0,89 |
| Photo 12 Mpx, tuiles | 854 | 778 | 716 | 1,09 | 0,90 | 0,98 |
| Photo sans perte | 1128 | 1123 | 1210 | 0,94 | 0,87 | 0,84 |
| Photo avec grain | 442 | 296 | 264 | 1,13 | 0,89 | 0,87 |
| Photo 10 bits avec grain | 507 | 327 | 269 | 1,23 | 0,93 | 0,90 |
| Photo avec CDEF | 288 | 266 | 243 | 1,10 | 0,91 | 0,91 |
| Photo 10 bits avec CDEF | 347 | 312 | 260 | 1,21 | 0,97 | 0,90 |
| **Moyenne géométrique, photos** | | | | **1,09** | **0,91** | **0,90** |
| Vidéo 720p (aom) | 16808 | 2522 | 1568 | 1,61 | 1,38 | 1,96 |
| Vidéo 720p 10 bits | 16441 | 2706 | 2042 | 1,33 | 1,08 | 1,65 |
| Vidéo 720p, haute qualité | 18728 | 3760 | 2749 | 1,37 | 1,74 | 2,24 |
| Vidéo 720p (SVT-AV1) | 13963 | 2039 | 1291 | 1,58 | 1,49 | 1,85 |
| Vidéo 720p 10 bits avec grain (SVT-AV1) | 17526 | 2949 | 1957 | 1,54 | 1,49 | 1,91 |
| Vidéo 720p, mouvement | 7226 | 894 | 601 | 1,53 | 2,04 | 2,68 |
| Vidéo 720p, mouvement, 4 tuiles | 7068 | 895 | 607 | 1,54 | 2,22 | 2,76 |
| Vidéo 256×144 | 669 | 249 | 182 | 1,39 | 1,81 | 1,81 |
| **Moyenne géométrique, vidéos** | | | | **1,48** | **1,62** | **2,08** |

- **Temps de processeur** : à 10 threads, heifer consomme 1,05 à 1,5 fois celui de dav1d sur les photos et 0,85 à 1,8 fois sur les vidéos.
- **Mémoire (pic du processus)** : à 1 thread, 2 à 35 % de plus que dav1d ; à 10 threads, 1,5 à 2,3 fois moins sur les vidéos (57 contre 84 Mo, 24 contre 56 Mo), mais 58 contre 27 Mo sur la photo de 12 Mpx.
- **WebAssembly (`simd128`, Node, 1 thread)** : mêmes pixels ; de `-23 %` à `-25 %` de temps sur les photos avec grain, `-55 %` sur la vidéo 256×144, entre `-6 %` et `+2 %` (bruit) sur les autres photos.
- **Encodeur AVIF** : fichiers identiques à l'octet près, temps inchangés.

### Ce qui a compté

1. Noyaux de prédiction inter hors ligne, à largeur constante et sur des tableaux de taille fixe : LLVM les vectorise ; la profondeur constante en 8 bits lui permet de choisir les décalages saturants.
2. Prédiction des images inter mise en file puis répartie entre les threads, au lieu d'un seul thread.
3. État inter lu dans une seule structure par unité, laissée à zéro à la création de l'image ; projection du champ de mouvement par séries de vecteurs égaux.
4. Grain construit ligne par ligne sur plusieurs threads.
5. Transpositions par double entrelacement en mémoire (`st4`) au lieu de tours de `zip`, surtout en 16 bits ; filtre de Wiener gardé en 16 bits.
6. Moins de threads pour les tuiles des petites images inter : `-14 %` de temps et `-38 %` de processeur sur le clip à 4 tuiles.

### Ce qui n'a rien donné (annulé)

La liste complète, tous codecs et toutes campagnes réunis, est dans [`PERF_DEAD_ENDS.md`](PERF_DEAD_ENDS.md).

### Où dav1d reste devant

- **Vidéo à plusieurs threads** : dav1d décode plusieurs images à la fois. `Decoder::decode_native` rend chaque image avant de recevoir la suivante ; l'analyse syntaxique d'une image à une tuile reste donc sur un seul thread (environ 62 % du temps à 10 threads). Il faudrait une API qui reçoit les images d'avance. (Ajoutée depuis : voir « images décodées d'avance » plus bas.)
- **Création des threads** : quatre groupes par image, 12 à 24 % du temps du thread principal à 10 threads. Un groupe permanent demande de partager les tampons autrement que par emprunt.
- **Vidéo à 1 thread** : heifer exécute 1,6 à 2 fois plus d'instructions que l'assembleur de dav1d, réparties sur toutes les étapes. Les instructions i8mm n'y sont presque pour rien : sans elles (`--cpumask neon`), dav1d ne perd que 0 à 1,7 %. Ni les instructions explicites ni l'assembleur ne sont permis ici ([`PROJECT.md`](PROJECT.md)).
- **Non mesuré** : la vitesse sur x86-64, avant comme après cette campagne, où dav1d a du code AVX2 et AVX-512.

## Suite de décembre 2026 : photos à un thread (branche `perf/av1-photo`)

Base `4a4835c`, même machine et même dav1d. Chaque étape est identique au bit près à dav1d sur 72 flux à 1, 4 et 10 threads.

**Correction** : les deux photos que la campagne précédente appelait « avec restauration » n'en ont pas, l'encodeur ne l'ayant pas choisie ; leurs lignes sont renommées plus haut. Dix photos qui l'utilisent vraiment (Wiener et filtre autoguidé) ont été ajoutées : à cette base, elles étaient les plus loin de dav1d, de 17 à 39 % derrière.

### Résultat

Millions de cycles par décodage à 1 thread, puis `h/d`, heifer rapporté à dav1d : en cycles à 1 thread, en temps minimal à 4 et 10 threads.

| Flux | Base | Maintenant | dav1d | Gain | `h/d` 1T | `h/d` 4T | `h/d` 10T |
|---|---:|---:|---:|---:|---:|---:|---:|
| Photo 2 Mpx, q40 | 31,1 | 28,5 | 28,4 | -9 % | 1,00 | 0,88 | 0,84 |
| Photo 2 Mpx, q20 | 54,2 | 51,8 | 52,8 | -5 % | 0,98 | 0,85 | 0,87 |
| Photo 2 Mpx, q6 | 83,8 | 83,3 | 88,1 | -1 % | 0,95 | 0,86 | 0,86 |
| Photo 4:4:4 | 58,5 | 55,1 | 55,8 | -6 % | 0,99 | 0,85 | 0,86 |
| Photo 10 bits | 60,9 | 54,2 | 53,1 | -11 % | 1,02 | 0,90 | 0,90 |
| Image de synthèse 720p | 5,9 | 5,9 | 5,2 | 0 % | 1,13 | 1,00 | 0,96 |
| Image de synthèse 4:4:4 | 8,8 | 8,8 | 8,1 | 0 % | 1,09 | 1,02 | 0,99 |
| Photo 12 Mpx | 127,6 | 121,9 | 117,9 | -4 % | 1,03 | 0,93 | 0,92 |
| Photo 12 Mpx, tuiles | 127,8 | 122,0 | 118,1 | -5 % | 1,03 | 0,90 | 0,94 |
| Photo sans perte | 187,4 | 187,6 | 200,7 | 0 % | 0,93 | 0,86 | 0,83 |
| Photo avec grain | 48,7 | 43,9 | 42,9 | -10 % | 1,02 | 0,89 | 0,87 |
| Photo 10 bits avec grain | 53,5 | 46,8 | 43,4 | -12 % | 1,08 | 0,92 | 0,90 |
| Photo avec CDEF | 43,3 | 41,5 | 39,6 | -4 % | 1,05 | 0,91 | 0,89 |
| Photo 10 bits avec CDEF | 50,7 | 44,8 | 41,8 | -12 % | 1,07 | 0,97 | 0,93 |
| Restauration, aom 4:2:0, q24 | 64,5 | 59,9 | 55,3 | -7 % | 1,08 | 0,93 | 0,89 |
| Restauration, aom 4:2:0, q40 | 49,4 | 44,4 | 39,7 | -10 % | 1,12 | 0,99 | 0,96 |
| Restauration, aom 4:4:4, q24 | 77,4 | 70,5 | 63,8 | -9 % | 1,10 | 0,92 | 0,93 |
| Restauration, aom 4:4:4, q40 | 58,5 | 53,8 | 47,2 | -8 % | 1,14 | 1,03 | 0,94 |
| Restauration, aom 4:2:0 10 bits, q24 | 74,5 | 64,6 | 60,0 | -13 % | 1,08 | 0,98 | 0,94 |
| Restauration, aom 4:2:0 10 bits, q40 | 56,7 | 47,6 | 44,1 | -16 % | 1,08 | 1,07 | 0,95 |
| Restauration, SVT-AV1 4:2:0, q24 | 80,1 | 65,7 | 62,1 | -18 % | 1,06 | 0,96 | 0,92 |
| Restauration, SVT-AV1 4:2:0, q40 | 57,0 | 47,0 | 42,2 | -18 % | 1,11 | 1,02 | 0,94 |
| Restauration, SVT-AV1 4:2:0 10 bits, q24 | 86,9 | 70,1 | 64,9 | -19 % | 1,08 | 0,97 | 0,94 |
| Restauration, SVT-AV1 4:2:0 10 bits, q40 | 61,4 | 48,8 | 44,1 | -20 % | 1,11 | 1,06 | 1,00 |
| **Moyenne géométrique** | | | | **-9 %** | **1,05** | **0,94** | **0,92** |

- **Vidéos, 1 thread** : `-3 %` de cycles en moyenne sur 8 clips, `-10 %` avec du grain en 10 bits, aucune perte.
- **WebAssembly (`simd128`, Node, 1 thread)** : mêmes pixels, de `0` à `-8 %` de temps.
- **Encodeur AVIF** : fichiers identiques à l'octet près, temps inchangés.

### Ce qui a compté

1. Restauration ligne par ligne, sur place : seules les lignes que lit la suivante sont gardées, au lieu de l'unité entière. Les photos restaurées par SVT-AV1 gagnent jusqu'à 20 %.
2. Transformées en 16 bits pour les blocs de 10 et 12 bits dont la somme des coefficients le permet.
3. Recherche des directions de CDEF sur 8 blocs côte à côte, et différences signées en 16 bits dans le filtre.
4. Prédiction directionnelle en 16 bits, bords intra copiés par vecteurs entiers.
5. Grain appliqué par blocs de taille fixe.
6. Bords verticaux du filtre de déblocage transposés une seule fois.
7. Contextes des coefficients lus d'un coup par masques, sans boucle de longueur variable.

### Ce qui n'a rien donné (annulé)

La liste complète, tous codecs et toutes campagnes réunis, est dans [`PERF_DEAD_ENDS.md`](PERF_DEAD_ENDS.md).

### Ce qui reste

- **Restauration** : 6 à 14 % derrière dav1d à 1 thread. L'écart est réparti entre la restauration, la prédiction intra et les petites transformées ; aucune étape ne domine.
- **Images de synthèse** : 9 à 13 % derrière, pour 0,7 million de cycles, surtout dans la lecture des palettes, symbole par symbole.
- **Non essayé** : transposer en 16 bits par mots de 64 bits dans le déblocage. Un essai isolé promet `-0,8 %` sur les photos de 10 bits, pour une quarantaine de lignes.

## Suite de décembre 2026 : images décodées d'avance (branche `perf/av1-video`)

Base `842bd05`, même machine et même dav1d. Chaque étape est identique au bit près à dav1d sur 72 flux à 1, 4 et 10 threads.

`Decoder::decode_ahead` reçoit plusieurs images d'un flux et en décode jusqu'à 8 à la fois, ou 16 petites. Le travail est découpé en petites tâches (lire, peindre, filtrer une ligne de superblocs), prises par n'importe quel thread dès que leurs références sont prêtes : aucun thread n'en attend un autre tant qu'il reste une tâche. Les fichiers `.avis` l'utilisent par lots de 1, 2, 4, 8 puis 16 images.

### Résultat

Millions de cycles par décodage à 1 thread, puis `h/d`, heifer rapporté à dav1d (moins de 1 : heifer devant) : en cycles à 1 thread, en temps médian à 4 et 10 threads. Contrairement aux tableaux précédents (`lto = "fat"`, `codegen-units = 1`), heifer est compilé avec le profil `release` par défaut de Cargo, celui de la plupart des programmes qui l'utilisent.

| Flux | Base | Maintenant | dav1d | `h/d` 1T | `h/d` 4T | `h/d` 10T |
|---|---:|---:|---:|---:|---:|---:|
| Vidéo 720p (aom) | 405,1 | 373,1 | 263,1 | 1,54 → 1,42 | 1,38 → 0,91 | 2,01 → 0,99 |
| Vidéo 720p 10 bits | 441,6 | 427,5 | 348,2 | 1,27 → 1,23 | 1,12 → 0,80 | 1,71 → 0,88 |
| Vidéo 720p, haute qualité | 612,2 | 587,9 | 462,7 | 1,32 → 1,27 | 1,79 → 0,91 | 2,40 → 1,02 |
| Vidéo 720p (SVT-AV1) | 327,9 | 306,3 | 215,0 | 1,52 → 1,42 | 1,51 → 1,02 | 1,83 → 1,05 |
| Vidéo 720p 10 bits avec grain (SVT-AV1) | 446,4 | 437,3 | 337,0 | 1,32 → 1,30 | 1,40 → 1,01 | 1,92 → 1,07 |
| Vidéo 720p, mouvement | 148,7 | 142,0 | 100,0 | 1,49 → 1,42 | 2,04 → 1,10 | 2,38 → 1,23 |
| Vidéo 720p, mouvement, 4 tuiles | 147,7 | 141,1 | 100,9 | 1,46 → 1,40 | 2,20 → 1,45 | 2,46 → 1,55 |
| Vidéo 256×144 | 41,6 | 39,5 | 30,9 | 1,35 → 1,28 | 1,78 → 0,92 | 1,76 → 0,96 |
| **Moyenne géométrique** | | **-5 %** | | **1,41 → 1,34** | **1,61 → 1,00** | **2,04 → 1,08** |

- **Fichiers `.avis` (40 images 720p, conversion RGBA comprise)** : `-2` à `-13 %` sur 1 thread, `-15` à `-21 %` sur 4, `-27` à `-29 %` sur 10. La première image sort aussi vite qu'avant. Avec deux groupes d'images, chacun reçoit la moitié des threads : `142 ms` → `81 ms` et `118 ms` → `77 ms` sur 10 threads.
- **Image par image (`decode_native`)** : les vidéos prennent 4 à 5 % de temps en moins sur 4 et 10 threads.
- **Photos, 1 thread** : de `-0,4` à `+0,5 %` de cycles sur sept photos, `+1 %` sur deux photos de 10 bits. À 4 et 10 threads, même vitesse à 2 % près.
- **Mémoire (pic, vidéo 720p)** : le décodeur seul prend 25 Mo sur 1 thread comme avant, `38` → `62 Mo` sur 4, `51` → `85 Mo` sur 10, pour les images décodées à la fois. Un fichier `.avis`, dont les images attendent aussi d'être rendues, prend 90 à 130 Mo de plus sur 4 ou 10 threads. Des lots de 8 images au lieu de 16 coûtent 4 % de vitesse et économisent 30 Mo.
- **Non mesuré** : WebAssembly et x86-64 pour cette étape.

### Ce qui a compté

1. Plusieurs images à la fois, sans attente bloquante entre les threads.
2. Images gardées par bandes de superblocs : une image peut lire les lignes finies d'une autre qui est encore en cours.
3. Filtres de mouvement à 8 coefficients : passer les coefficients en tranche de longueur variable. Avec une longueur constante, LLVM vectorise chaque échantillon à part au lieu d'en calculer 16 côte à côte ; sans la borne de 8 coefficients, le profil par défaut déroule la boucle et perd tout le gain.
4. Niveaux du filtre de déblocage calculés une fois par bloc, et aucun bord cherché à l'intérieur des grands blocs sans résidu.
5. Déformations calculées sur des octets signés, bords des références remplis par écritures de 16 échantillons.

### Ce qui n'a rien donné (annulé)

La liste complète, tous codecs et toutes campagnes réunis, est dans [`PERF_DEAD_ENDS.md`](PERF_DEAD_ENDS.md).

### Où dav1d reste devant

- **1 thread** : l'écart est réparti entre les déformations, la lecture des vecteurs candidats, le déblocage et les moyennes de deux prédictions.
- **10 threads** : la lecture des symboles d'une image à une tuile reste en série. Sur le clip SVT-AV1, les deux premières images portent 245 des 295 Ko. L'écart le plus grand est celui du clip à 4 tuiles.
- **`.avis`** : la conversion en RGBA se fait sur le thread qui appelle, soit la moitié de son temps à 10 threads. `decode_sequence_reader`, qui lit un fichier au fur et à mesure, décode encore image par image.

**Leçon de mesure** : comparer aussi avec le profil par défaut de Cargo. Une étape gagnait 9 % avec `lto = "fat"` et perdait 4 % par défaut.

## Nuit du 23 au 24 décembre 2026 : photos sous dav1d, vidéos aussi sur 4 et 10 threads

Apple M5 (4 cœurs performants, 6 cœurs économes), profil `release` par défaut, face à dav1d 1.5.5 (NEON). Départ : `fce5d1a3`. Chaque valeur est le temps de heifer divisé par celui de dav1d, avant → maintenant ; sous 1, heifer est plus rapide. Bruit : environ 0,4 % sur 1 thread (cycles), 1 à 3 % sur 4 et 10.

### Résultat : images fixes

| Catégorie | 1T | 4T | 10T |
|---|---:|---:|---:|
| Photos 12 bits | 0,62 → 0,59 | 0,65 → 0,58 | 0,68 → 0,54 |
| Textures | 0,88 → 0,83 | 0,87 → 0,80 | 0,91 → 0,79 |
| Photos sans perte | 0,91 → 0,86 | 0,89 → 0,80 | 0,93 → 0,84 |
| Photos 8 bits, 1 ou 2 tuiles | 0,98 → 0,94 | 0,90 → 0,79 | 0,90 → 0,79 |
| Photos 8 bits, 8 tuiles | 0,94 → 0,90 | 0,96 → 0,87 | 1,10 → 0,91 |
| Photos 10 bits, 1 tuile | 1,05 → 0,98 | 0,97 → 0,79 | 0,90 → 0,78 |
| Photos 10 bits, 8 tuiles | 0,96 → 0,90 | 1,03 → 0,88 | 1,20 → 0,90 |
| Photos avec grain | 0,99 → 0,95 | 0,97 → 0,87 | 1,01 → 0,89 |
| Petites images, 64 à 512 px | 0,99 → 0,92 | 0,88 → 0,66 | 0,71 → 0,53 |
| Captures de jeux | 0,99 → 0,94 | 0,97 → 0,83 | 0,91 → 0,81 |
| Images détourées 4:4:4 | 1,03 → 0,97 | 1,02 → 0,90 | 0,92 → 0,85 |
| Icônes | 1,10 → 0,96 | 0,95 → 0,84 | 0,88 → 0,77 |
| Photos avec restauration | 1,11 → 1,00 | 1,03 → 0,79 | 0,95 → 0,79 |
| Photo très compressée (q20) | 1,16 → 1,01 | 1,17 → 1,00 | 1,07 → 0,99 |
| Écrans et images de synthèse | 1,08 → 0,93 | 1,12 → 0,91 | 1,12 → 0,88 |
| 39 Mpx, 16 tuiles | 0,94 → 0,91 | 1,01 → 0,91 | 1,21 → 0,95 |
| Super-résolution | 1,88 → 0,55 | 1,61 → 0,73 | 1,36 → 0,73 |

### Résultat : vidéos (`decode_ahead`)

| Extrait | 1T | 4T | 10T |
|---|---:|---:|---:|
| `h1_aerial_svt` | 1,46 → 1,11 | 1,03 → 0,75 | 1,09 → 0,78 |
| `h2_rush_svt` | 1,39 → 1,12 | 1,27 → 0,97 | 1,26 → 0,97 |
| `h3_ducks_svt` | 1,24 → 1,00 | 0,94 → 0,72 | 0,90 → 0,66 |
| `h4_minecraft_svt` | 1,12 → 0,97 | 0,68 → 0,57 | 0,77 → 0,68 |
| `h5_screen_svt` | 1,22 → 1,01 | 1,00 → 0,84 | 1,06 → 0,87 |
| `h6_aerial_aom_2tiles` | 1,50 → 1,22 | 1,53 → 1,09 | 1,63 → 0,98 |
| `v1_vid` | 1,41 → 1,15 | 0,88 → 0,66 | 0,97 → 0,66 |
| `v2_vid10b` | 1,26 → 1,02 | 0,78 → 0,58 | 0,89 → 0,61 |
| `v3_vid_hq` | 1,29 → 1,10 | 0,92 → 0,67 | 1,06 → 0,85 |
| `v4_svt` | 1,41 → 1,10 | 1,04 → 0,78 | 1,04 → 0,83 |
| `v5_svt10b_grain` | 1,33 → 1,14 | 0,99 → 0,84 | 1,07 → 0,89 |
| `v6_move` | 1,38 → 1,16 | 1,10 → 0,88 | 1,23 → 0,96 |
| `v7_move_tiles` | 1,37 → 1,15 | 1,48 → 1,18 | 1,60 → 1,16 |
| `v8_sea` | 1,28 → 1,16 | 0,92 → 0,86 | 0,98 → 0,92 |
| **Moyenne géométrique** | **1,33 → 1,10** | **1,02 → 0,80** | **1,09 → 0,83** |

### Résultat : 3 412 images AVIF du web

| | 1T | 4T | 10T |
|---|---:|---:|---:|
| Temps total | 1,02 → 0,96 | 0,93 → 0,82 | 0,91 → 0,80 |
| Moyenne géométrique, image par image | 1,08 → 1,02 | 0,93 → 0,79 | 0,84 → 0,71 |
| Images où heifer est plus rapide | 29 → 49 % | 77 → 93 % | 85 → 96 % |

**Pixels** : 2 496 comparaisons au bit près avec dav1d sur 1, 4 et 10 threads, et 3 412 images du web, sans aucune différence.

### Ce qui a compté

1. **Images fixes en petites tâches** (`still.rs`) : lecture par rangée de superblocs, peinture, filtres et copie dans un même graphe de tâches, sans barrière entre les étapes. C'est le gain principal à 4 et 10 threads.
2. **Super-résolution** : agrandir 16 lignes à la fois, et seulement les lignes que la restauration lit.
3. **Symboles** : lire d'abord le symbole le plus probable, choisir les voies d'une CDF par masque, lire les signes dans une boucle à part (`-4,5 %` d'instructions).
4. **CDEF** : directions de 8 blocs à la fois en vecteurs ; sommes sans recentrage des échantillons ; une seule vérification de bornes par bloc.
5. **Restauration** : Wiener à 5 coefficients quand les coefficients extérieurs sont nuls ; bandes à cheval sur deux rangées restaurées sur place.
6. **Vidéo à tuiles** : donner les vecteurs et les CDF avant la fin de la lecture (`-17 %` à 10 threads), lire d'abord la tuile que les autres images attendent, filtrer chaque rangée dès qu'elle est lue (`-7 %` sur l'extrait à 4 tuiles), filtrer les rangées dans n'importe quel ordre et faire le champ de mouvement avant les tuiles (`-7 %` sur le même).
7. **Mouvement** : filtres avec juste le nombre de coefficients utile (`-2,2 %`), déformations dont les lignes partagent leur filtre (`-4 %`), blocs à cheval sur deux bandes lus sur place (la copie prenait 13 % du temps processeur d'un extrait à 4 threads), filtres sur des échantillons non signés, les deux plans de chroma préparés ensemble, vecteurs temporels lus par rangée : ensemble, `-4,5 %` sur 14 extraits à 1 thread. Puis moyenne de deux copies faite sans passer par 16 bits, et aucune prédiction sous la dernière rangée de blocs (`-1,3 %` ensemble).
8. **Petites opérations** : transpositions des petits blocs (`-0,7 %`), DC avec la largeur connue à la compilation, contextes des coefficients par table, DC seul lu sans appel, CfL en 16 bits (`-1,3 %` en 4:4:4), carrés du déblocage centrés sur les bords (`-0,4` à `-0,7 %` avec le CfL).
9. **Mémoire** : deux rangées de blocs par tuile au lieu de toute l'image, étapes de peinture de 24 octets au lieu de 128, filtres dans l'image elle-même. Une photo de 21 Mpx passe de `151` à `75 Mo` à 4 threads et de `157` à `79 Mo` à 10 (dav1d : `73` et `75`). La vidéo à 2 tuiles passe de `112` à `86 Mo` à 10 threads au fil de la nuit.
10. **Une image inter à la fois** (`decode_native`) : elle passe par les tâches de `decode_ahead`, ce qui retire 750 lignes et 14 % du temps à 4 et 10 threads.
11. **Images en avance** : lire d'abord les symboles que les images suivantes attendent, mais pour un thread de moins que leur nombre. Pour toutes, 4 threads gagnaient encore 1,5 % et prenaient 3 à 7 Mo de plus.
12. **Mémoire des images précédentes** : sur 1 thread, une image est décodée dans celle d'une image qui ne sert plus. Avec les deux vecteurs d'une pile comparés à la fois et les niveaux de déblocage lus aux seuls bords : `-2,1 %`, pour 0,4 Mo de plus.
13. **Milliers de petites tuiles** : quelques tuiles ouvertes à la fois. Un fichier de 128 Ko demandait 837 Mo, il en prend 117 à 130.

### Ce qui n'a rien donné (annulé)

La liste complète, tous codecs et toutes campagnes réunis, est dans [`PERF_DEAD_ENDS.md`](PERF_DEAD_ENDS.md).

### Où dav1d reste devant

- **Vidéo, 1 thread** : 10 % de plus en moyenne sur 14 extraits, de 0,97 à 1,22. L'écart est réparti entre la compensation de mouvement et les filtres. heifer exécute environ 1,3 à 1,5 fois plus d'instructions, faute d'instructions NEON que le Rust sûr n'atteint pas.
- **Vidéo à tuiles** : proche de son rapport sur 1 thread, donc limitée par lui.
- **Photos très filtrées, 1 thread** : une quinzaine d'images prises une à une restent entre 1,00 et 1,05. Le noyau CDEF en 8 bits occupe déjà les 4 unités vectorielles du M5.
- **Images du web, 1 thread** : devant au total, mais 2 % derrière en moyenne géométrique : encore plus lent sur un peu plus de la moitié des images.
- **Mémoire** : la plupart des vidéos en prennent plus que dav1d à 4 et 10 threads, et quelques images fixes de 0,4 à 1,7 Mo de plus.
- **x86-64** : dav1d est 2 à 3,6 fois plus rapide (machines de GitHub, avant les derniers changements). Mieux depuis : voir la partie suivante.
- **Non mesuré** : la mémoire sous Linux.

## Nuit du 26 au 27 décembre 2026 : x86-64

Chaque valeur est le temps de heifer divisé par celui de dav1d 1.5.5, version 1.11.0 → maintenant ; sous 1, heifer est plus rapide. Moyennes géométriques.

**x86-64** : AMD EPYC 7B12 (4 cœurs, 8 threads, machine Google Colab), compilation par défaut, donc SSE2 seul, face au code AVX2 de dav1d. 14 photos et 4 vidéos (`decode_ahead`).

| x86-64 | 1T | 4T | 8T |
|---|---:|---:|---:|
| Photos | 2,22 → 1,54 | 1,27 → 1,01 | 1,35 → 1,07 |
| Vidéos | 2,46 → 1,85 | 0,93 → 0,80 | 1,06 → 0,94 |

**Apple M5** : 87 images fixes et 14 vidéos.

| M5 | 1T | 4T | 10T |
|---|---:|---:|---:|
| Images fixes | 0,88 → 0,86 | 0,82 → 0,80 | 0,81 → 0,79 |
| Vidéos | 1,10 → 1,09 | 0,80 → 0,79 | 0,85 → 0,85 |

Sur 1 thread, sur M5, aucune image fixe n'est plus lente que dav1d ; avant, neuf l'étaient, de 3 % au plus.

### Ce qui a compté sur x86-64

SSE2 n'a qu'un produit rapide de deux nombres de 16 bits vers 32 bits, `pmaddwd`, qui en fait deux et les additionne. LLVM le trouve quand le code écrit ces sommes par paires de voisins, déjà entrelacés, et ne les défait pas (`black_box` entre les produits et les additions) :

1. **Transformées** : DCT de 16 et 32 points sur toutes les voies ensemble, rotations en `i16`, transposition par entrelacements.
2. **Prédiction entre images** : filtres horizontaux et verticaux, en 8 et 10 bits, déformations, moyennes pondérées.
3. **Filtres d'image** : restauration en produits de 16 bits, transposition par paires d'octets avant le déblocage.
4. **Prédiction intra** : couleurs prédites depuis la luminance, filtre récursif ; grain des couleurs par 16.

L'assembleur obtenu avec `--emit asm` n'est pas celui d'une compilation normale : désassembler le programme lui-même.

### Où dav1d reste devant

- **x86-64, 1 thread** : heifer exécute 2 à 2,6 fois plus d'instructions sur les vidéos, faute d'AVX2. L'écart est réparti entre toutes les étapes.
- **M5, vidéos sur 1 thread** : 9 % de plus en moyenne, de 0,97 à 1,23.

## 27 décembre 2026, matin : 1 thread

Même mesure que la nuit, avant → après la matinée, moyennes sur six placements du code au hasard pour x86-64. Ce matin, sur une autre machine du même modèle, le point de départ donnait 1,56 et 1,90 au lieu de 1,54 et 1,85.

| 1 thread | x86-64 | M5 |
|---|---:|---:|
| Photos (x86-64), images fixes (M5) | 1,56 → 1,51 | inchangé |
| Vidéos | 1,90 → 1,84 | 1,083 → 1,075 |

Sur x86-64, avec 4 threads : photos 0,98 → 0,96, vidéos 0,84 → 0,81 ; avec 8, 1,05 → 1,01 et 0,93 → 0,94.

Sur M5, en cycles et non plus en temps, six images fixes sur 87 sont entre 0,5 et 2,5 % plus lentes que dav1d, avant comme après.

Ce qui a compté :

1. **Symboles (x86-64)** : voies de 17 bits dans les petites CDF (photos 0,990) ; `leading_zeros()` par une table, car `bsr` coûte 8 opérations sur AMD (0,982) ; cible choisie avant l'adaptation (0,990).
2. **Déformations et masques en 8 bits (x86-64)** : produits de `pmaddwd`, vidéos 0,986 puis 0,985.
3. **Tampons des déformations gardés d'un bloc à l'autre** au lieu d'être remis à zéro : vidéos 0,987 sur M5, rien sur x86-64.
4. **Mémoire de l'image précédente gardée** quand aucune image ne sort des références : vidéos 0,996 sur M5.

Le M5 et l'EPYC ne demandent pas la même chose : le premier attend chaque symbole, et un calcul de moins mais plus tard le ralentit ; le second est limité par le nombre d'instructions.

**Compilé pour des processeurs x86-64 plus récents** (1 thread, face à dav1d) : les formules pour `pmaddwd` ne servaient qu'à la compilation par défaut, et `-C target-cpu=x86-64-v3` ralentissait donc les vidéos. Elles servent maintenant à toutes.

| `target-cpu` | Photos | Vidéos |
|---|---:|---:|
| par défaut (SSE2) | 1,51 | 1,84 |
| `penryn` (SSE4.1, comme sur les Mac Intel) | 1,49 | 2,13 → 1,88 |
| `x86-64-v3` (AVX2) | 1,39 | 1,93 → 1,75 |
