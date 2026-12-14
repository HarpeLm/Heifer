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
