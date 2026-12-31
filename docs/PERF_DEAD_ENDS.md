# Essais de vitesse qui n'ont rien donné

À lire avant tout travail de vitesse, et à compléter après : un essai annulé qui n'est pas écrit ici sera refait.

- **Chercher d'abord ici** l'étape visée. Un essai déjà fait ne se refait que si la condition de la dernière colonne est remplie, ou avec une raison nouvelle, écrite dans la ligne.
- **Une ligne par essai**, ajoutée le jour même : ce qui a été changé, l'effet mesuré, la cause si elle est connue (« non cherchée » sinon), et ce qui changerait la réponse.
- **Effet** : temps ou cycles, sur 1 thread sauf mention contraire. `1,003` veut dire 0,3 % plus lent. Mesuré sur Apple M5 sauf mention contraire : sur x86-64, la réponse peut être différente.
- **Sous 1 %, se méfier** : le même code, avec ses fonctions rangées autrement, varie de ± 1 % et parfois bien plus. Pour trancher, relier chaque version plusieurs fois avec un ordre de fonctions au hasard (`-order_file` sur macOS) et comparer les moyennes. Les lignes marquées « dans le bruit » n'ont pas de réponse sûre. Sous Linux, `RUSTFLAGS="-C llvm-args=-align-all-functions=6"` pour toutes les versions comparées suffit presque : un essai à +1,2 % y donne -0,2 %. Le chiffre final se mesure sans cette option.

Ce qui a marché est décrit dans [`AVIF_DECODE_PERF_EXPERIMENTS.md`](AVIF_DECODE_PERF_EXPERIMENTS.md) pour l'AV1, et dans [`CHANGELOG.md`](../CHANGELOG.md).

## Leçons communes

1. **LLVM vectorise une forme précise de la boucle.** Tableaux de taille fixe et fonctions hors ligne aident. Une fermeture non intégrée ou une largeur variable font souvent tout perdre. Regarder l'assembleur avant de conclure.
2. **Un gain en essai isolé ne vaut rien** tant qu'il n'est pas mesuré dans le décodeur entier.
3. **Mesurer avec le profil `release` par défaut** : un essai gagnait 9 % avec `lto = "fat"` et perdait 4 % par défaut.
4. **Un gain sur M5 peut être une perte sur x86-64**, et l'inverse : NEON sépare les voisins en une instruction, SSE2 non.
5. **Quand les threads sont occupés à 97 % ou plus**, l'ordre des tâches ne peut plus rien donner : seul compte le travail total.
6. **`std::arch` ne sert à rien sans `unsafe`** : une fonction ordinaire n'a pas le droit d'appeler une fonction `#[target_feature]`, même pour NEON ou SSE2, toujours présents (rustc 1.100.1).
7. **L'assembleur de `cargo rustc -- --emit asm` n'est pas celui d'une compilation normale** : des boucles y sont vectorisées et ne le sont plus dans le vrai programme. Désassembler la bibliothèque construite par `cargo build --release`. De même, un essai isolé avec `codegen-units=1` a choisi une forme que ThinLTO défait : compiler avec `codegen-units=16`.
8. **Compter sur la quatrième image, pas sur la première** : `vec![0; n]` est gratuit la première fois, puis glibc efface la mémoire rendue par l'image d'avant. 4,6 Mo par image de 2 Mpx sont restés cachés ainsi dans les profils de callgrind.
9. **La place de la pile change les temps.** Un tableau à cheval sur deux pages ralentissait une vidéo de 40 à 76 %, selon la longueur des arguments et des variables d'environnement. Un écart sur une seule vidéo se remesure avec une variable d'environnement de longueurs diverses, et les tableaux des boucles chaudes s'alignent (`repr(align(64))`).

## AV1, décodeur

### Symboles et coefficients

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| Recherche vectorielle du symbole | 0 à +5 % | non cherchée | SIMD explicite permis |
| Recherche sans branche dans les petites CDF (`entropy-02`) | +0,8 à +1 % | non cherchée | |
| Vecteurs qui se chevauchent dans `adapt` | +2,7 % | non cherchée | |
| Recherche du symbole par table dans `adapt` | jusqu'à +9 % | non cherchée | |
| Cibles choisies par déplacement conditionnel | +5,7 % | non cherchée | |
| Produits sans mise à l'échelle | -0,2 % sur cœur performant, +1,1 % sur cœur économe | | |
| `coeffs` hors ligne | +0,7 % | | |
| Table des vitesses d'adaptation ; décodeur local dans les palettes | 0 | | |
| Palettes : contexte sans branchement, état local, lecture à 3 valeurs déroulée | -0,5 à +3 % | non cherchée | |
| Remplissages de contextes par masque, `fill_rect` | 0 ; +0,7 % | | |
| Remplissages de contextes par paires | 0,998, dans le bruit | | |
| `try_into()` d'avance dans `LevelReader::read` | plus lent, mesuré avec deux autres changements | vérifications en trop | essayé seul |
| Contextes lus à leur taille exacte | +0,6 % | | |
| Table du parcours cherchée plus tard | 0 | | |
| Moins d'écritures dans les contextes de blocs | -0,8 % d'instructions, 0 en cycles | | |
| x86-64, trois produits en un dans `symbol4`, voies de 17 bits | 1,011 sur 7 photos | le décalage des trois champs avant chaque produit coûte plus que le produit gagné | fait le 27 décembre : voies de 17 bits partout, 0,990 sur les photos |
| ARM, la même idée avec le biais et le masque chargés ensemble, ou l'addition avant le choix | 0,995 ± 0,003 et 1,002 ± 0,004 sur 3 extraits | seul le biais gagne à être chargé : ces voies de 17 bits sont gardées sur ARM, 0,995 sur 14 extraits | |
| Bloc remis à zéro sans effacer ses couleurs de palette | dans le bruit | | |
| M5, cible choisie avant `adapt`, d'après la différence déjà calculée | 1,014, pour 1 % d'instructions en moins | le M5 attend le symbole : ce calcul le retarde ; gardé sur x86-64 (0,990 ± 0,005 sur les photos) | |
| x86-64, la même idée avec un `xor` de plus au lieu de la différence déjà calculée | 0 | | |
| M5, symbole choisi avant `adapt` (`CHOOSE_FIRST`), essayé à nouveau dans `LevelReader` | +3,5 à +4 % | deux lectures de suite dans le même contexte attendent plus longtemps | |
| M5, `read_br` hors ligne | +2 % | le décodeur de symboles passe par la pile, et quatre constantes sont refaites à chaque appel | |
| M5, `Signs::read` en version par cas, table des quantificateurs, `levels` effacé seulement où il a servi | légère perte | effacer un nombre fixe d'octets coûte moins que des boucles ; six copies de la fonction | |

### Transformées et résidu

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| Supprimer l'aller-retour par `residual` (`transform-01`) | +2,4 à +9,8 % | LLVM ne vectorise plus | |
| Autres formes 1D et 2D (`transform-03`, `-03b`, `-04`, `-06`) | 0 à +5,8 % | non cherchée | |
| `zip` générique sur la largeur | photos +50 % | la version 8 bits n'est plus vectorisée | |
| Tables de cosinus opaques | +0,7 % | | |
| Une fonction de transformée par plan | +1,7 % | | |
| x86-64, DCT par voies : zéros écrits avant la permutation | 1,003 sur 8 photos | moins de produits, mais une copie en plus | zéros déjà écrits en amont |
| x86-64, ordre de départ de la DCT 64 écrit en entier, comme pour les DCT 16 et 32 | 5398 instructions au lieu de 2438 et une boucle de 800 | non cherchée ; avec `array::from_fn`, la boucle reste | |

### Prédiction intra

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| Copie élargie des bords, `fill_block` à largeur constante (`predict-01`, `-02`) | -1,8 à +0,3 %, dans le bruit | mesuré sur une machine chargée | mesure au calme |
| Filtre des bords et suréchantillonnage en vecteurs ; bords préparés à part ; filtre intra en 16 bits | 0 | | |
| CfL 4:2:0 à nombre de lignes fixe | +1,5 % d'instructions | | |
| Filtre des bords et suréchantillonnage ensemble, en vecteurs entiers | +0,8 % | chacun seul : 0 | |
| Bord gauche par carrés de 8×8 | 0 | les carrés de 16×16 gagnent 0,6 % | |
| Plans remplis d'avance | +0,4 % | | |
| x86-64, sommes du DC déroulées pour les blocs carrés | 1,002 ± 0,006, pour 0,6 % d'instructions en moins | | |

### Compensation de mouvement

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| Multiplications 8 bits élargies (`umlal`) ; coefficients séparés par signe | 0, parfois plus lent | des blocs plus larges font aussi bien | |
| Filtre à 8 coefficients de longueur constante | perd le gain des tranches | LLVM vectorise chaque échantillon à part au lieu de 16 côte à côte | nouvelle version majeure de LLVM |
| Filtre vertical avec des coefficients en tranche | 0 par défaut, +7 % avec `lto = "fat"` | | |
| Autres variantes des filtres à 8 coefficients | +8 à +18 % | non cherchée | recherche automatique de variantes |
| Boucle de recentrage déroulée | plus lent | | |
| `translation` toujours en ligne | +1,5 % | | |
| Mélange ligne par ligne par fermeture | +0,6 à +3,2 % | | |
| Copie à part pour les échantillons entiers | 1,000 | | |
| Bords des références réécrits | 1,003 | | |
| Bords des références : côtés gauche et droit remplis par morceaux entiers (`as_chunks_mut`, `fill`) | 1,000 sur 3 vidéos | seule la copie de l'intérieur sous cette forme gagne : 0,997 sur 6 vidéos, gardée le 30 décembre 2026 | |
| Blocs voisins de même mouvement prédits en un seul, quand les premiers n'ont pas de résidu (1 thread) | 1,003 à 1,011 sur 6 vidéos ; sur 8 places de la pile, `v6` 0,997 et `h6` 1,006 | image exacte et jusqu'à 1,1 % d'instructions en moins, mais 3 à 35 % des prédictions gardées se rejoignent, et les garder coûte 0,6 % | des prédictions déjà mises en file, comme dans `decode_ahead`, sur plusieurs threads |
| Seconde passe sur 16 bits quand les échantillons d'un bloc sont proches (sommes modulo 2^16, centre retiré dans l'arrondi) | 1,000 sur 6 vidéos, de 0,997 à 1,005 | image exacte, 66 instructions au lieu de 102 par ligne de 32, et 17 à 75 % des pixels y ont droit ; mais chercher le minimum et le maximum coûte autant | l'étendue d'un bloc connue sans la chercher |
| Filtre vertical au demi-pixel qui additionne les lignes symétriques | 0,997 | dans le bruit, pour une cinquantaine de lignes | |
| Copie de blocs entiers avec `chunks_exact` ou `first_chunk` | 0,995 à 1,001 | chaque ligne devient un `memcpy`, ou rien ne change | |
| Bord répété par une copie de l'intérieur et un remplissage | dans le bruit, 1,023 sur un extrait | | |
| Référence en une bande cherchée une fois par bloc, au lieu d'une fois par fenêtre, warp compris | 0,995 ± 0,007 sur 14 vidéos | 3 % de gagné sur deux vidéos, 2 % de perdu sur une autre, pour 60 lignes | fait le 29 décembre 2026, avec les mélanges de blocs entiers sans passage en 16 bits : 0,989 ensemble |
| x86-64, 10 bits : produits signés et coefficients gardés par ligne | 1,020 sur un extrait, pour 2,7 % d'instructions en moins | les coefficients sont rechargés à chaque produit | produits groupés sans rechargement |
| x86-64, filtre vertical par tranches de 16 dès 32 de large | -1,1 à +1,1 % d'instructions | 125 valeurs mises de côté sur la pile avec 8 coefficients, rien de changé avec 6 | |
| x86-64, filtre vertical : chaque paire de lignes entrelacée une seule fois, 8 colonnes à la fois | +5 à +7 % d'instructions sur l'extrait qui s'en sert le plus, avec deux ordres des coefficients ; temps non mesuré | LLVM range les coefficients dans l'autre ordre et ajoute 16 à 24 permutations par boucle ; la meilleure forme isolée n'en gagnait que 10 % (50 instructions au lieu de 56), et sans `& all` les `pmaddwd` disparaissent | fait le 29 décembre 2026 dès 16 de large : huit colonnes par somme, coefficients passés une fois par `black_box` et `& all` ; vidéos en AVX2 -5 %, 0 à -2 % sinon |
| x86-64, cette même forme mise dans `pairs::row`, pour servir aussi au filtre 10 bits | 1,047 sur 4 vidéos ; 1,21 sur celle en 10 bits ; 1,17 et 1,62 sans `& all` et dès 8 de large | en 8 de large, LLVM déroule tout : 3445 instructions au lieu de 337 | |
| x86-64, 35 autres formes des warps, essayées par un outil dans un programme à part | 0 en SSE2 ; en AVX2, enlever `black_box` suffit | | |
| x86-64, 57 autres formes des transformées 1D, essayées par le même outil | 0 en SSE2 ; en AVX2, DCT 16 et 32 seules de 7 à 33 % plus rapides, mais 0 à 4 % sur un bloc entier | elles pèsent peu dans une photo | |
| x86-64, `masked` avec une fonction par largeur, comme `average_w` | plus lent | `pmaddwd` perdu, 33 `imul` à la place | |
| x86-64, mélange par masque (`masked`) avec `pmaddwd` | 8 bits : 52 M d'instructions au lieu de 43 ; 10 bits : 61 au lieu de 64 | LLVM s'en sort déjà bien ; l'appel par ligne coûte ce que le produit gagne | |
| Filtre vertical par groupes de 2 ou 4 lignes, dont les lignes d'entrée sont partagées | 0,995 à 0,997 sur les 2 extraits qui s'en servent le plus | un seul des deux en profite | |
| 10 bits, coefficients du centre coupés en deux pour rester sur 16 bits | 0,986 sur 2 extraits, soit 0,998 sur l'ensemble | trop peu de vidéos en 10 bits s'en servent | gain doublé |
| x86-64, divisions retirées des boucles sur les blocs (`step_by`) | 1,005 ± 0,008 | | |
| x86-64, bord des références (`RefPlane::pad`) : chemin à part pour les blocs dont les colonnes sont dans l'image | 1,002 ± 0,02, pour 0,4 % d'instructions en moins | | |
| x86-64, préparation de chaque bloc (`predict_inter`, `translation`, `translate`, `window`) : plafond mesuré en sautant les calculs de pixels | 5 % d'une vidéo en tout, rien réécrit | déjà étalé sur des centaines de lignes | une forme qui prédit les deux plans de couleur ensemble |

### Déformations (warp)

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| Autres découpages du noyau | gain en essai isolé, 0 ou perte dans le décodeur | non cherchée | |
| Coefficients transposés dans les registres | +3 %, puis 0 une fois corrigé | | |
| Sommes par paires | 0 | LLVM les remet comme avant | SIMD explicite permis |
| Lignes déformées partagées entre blocs 8×8 superposés (trois variantes) | 0,94 à 1,07 selon l'extrait, et d'un passage à l'autre | les instructions augmentent presque partout : LLVM vectorise d'une ligne à l'autre quand leur nombre varie, et recentre à chacun des 8 chargements | |
| Les mêmes, avec 8, 15 ou jusqu'à 135 lignes fixes et le recentrage fait avant | 1,007 à 1,026 sur 2 extraits | LLVM vectorise encore d'une ligne à l'autre ; copies et valeurs mises de côté sur la pile | sans copie ni choix en plus |
| Ligne déformée recentrée une fois, à travers `black_box` | 0,97 à 1,03, pour 1 à 6 % d'instructions en moins | non établi ; sans doute la ligne écrite puis relue aussitôt | |
| Coefficients de déformation sur 16 bits | 0,999 | | |
| x86-64, `warp_sum` sur des tableaux de 8 | 0, même assembleur | 64 produits un par un restent | |
| Fenêtre de 15 lignes fixes quand elles sont dans une seule bande | 0,998 ± 0,003 | jusqu'à 2,8 % d'instructions en moins, qui ne coûtaient rien | |
| x86-64, un seul noyau pour tous les warps, sans les variantes à filtres égaux | 1,029 sur 4 extraits, 1,074 sur le pire | ces variantes prennent 6 à 13 instructions par valeur, le cas général 21 au mieux | |
| x86-64, filtres horizontaux quatre par quatre, comme les verticaux | 104 M d'instructions au lieu de 101 | la boucle sur 15 lignes est déjà bien compilée | |
| x86-64, sommes des quatre filtres gardées dans les registres (`& all`, comme dans `add`) au lieu de `black_box` | 18 % des instructions d'un extrait au lieu de 7 | `pmaddwd` perdu, 32 `imul` à la place, que le masque soit mis avant ou après la transposition | |
| M5, coefficients tournés par entrelacement ou par mots de 64 bits | 1,019 et 1,016 | LLVM le fait déjà avec `tbl` | |

### Vecteurs de mouvement

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| Pile de vecteurs candidats en `i16` | 0 | | |
| Recherche dans la pile entière | 1,001 | | |
| Champ de mouvement sur 8 octets par entrée | -0,4 %, dans le bruit | | testeur de placement disponible |
| Échantillons temporels répétés non relus | 0,998, dans le bruit | | testeur de placement disponible |
| Tri de la pile de vecteurs sans branches | 1,001 ± 0,002 | la pile est trop courte | |
| `mvs_to_save` sans branches | 1,004, avec le tri dans le même essai | | |
| `scan_row`, `scan_col` et `add_ref_mv_candidate` toujours en ligne | dans le bruit | LLVM garde `add_ref` hors ligne | |
| `temporal_scan` avec des boucles comptées | +1,6 % sur un extrait | non cherchée | |
| Sortie immédiate de `add_ref` pour un voisin intra | dans le bruit | | |
| Recherche des vecteurs candidats : une seule fonction d'ajout, une version par nombre de références, ou la première correspondance d'abord | 0,996 ± 0,004, 0,999 ± 0,005 et 0,996 ± 0,003 sur les 3 extraits les plus concernés | moins d'instructions, qui ne coûtaient presque rien | |

### Déblocage

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| Voies `i16` et arêtes horizontales fusionnées (`deblock-04`) | +6,8 à +8,3 % | registres renvoyés en mémoire | |
| Prototype complet, niveau constant, chargement partiel (`deblock-00` à `-02`) | dans le bruit | | |
| Transpositions par valeur ; réseau de `zip` en 8 bits ; entrelacement variable ou 4 fois par 2 | +3 à +7 % ; +15 à +20 % ; +4 à +10 % | le double entrelacement en mémoire (`st4`) est meilleur | |
| Transpositions en 16 bits par mots de 64 bits | plus lent | un essai isolé promettait -0,8 % | |
| Sauter un groupe de lignes plates | 0 | | |
| Sauter les filtres réécrits ensuite ; sorties anticipées ; sommes des filtres larges | 1,008 ; 1,003 ; 0,993 à 1,005 | | |
| Débloquer et garder les vecteurs après chaque rangée de superblocs (1 thread) | 1,010 | même raison supposée que pour CDEF | x86-64 ou 4K |
| x86-64, partie centrale du filtre dans sa propre fonction | 1,001 ± 0,005 ; vidéos 0,995 ± 0,010 | | |
| M5, sortie anticipée quand aucun échantillon ne change (`filter_group`) | +2,6 % sur un extrait en 1080p | branches mal prédites | |
| M5, calcul de `flat` retardé, tampons gardés par thread, déblocage par bandes contiguës sur 1 thread | 0,9995 sur 14 vidéos : -1 % sur deux, +1,3 et +0,7 % sur deux autres | retarder `flat` coûte sur les images pleines d'arêtes | les bandes contiguës et les tampons, sans toucher à `filter_group` |
| M5, niveaux des arêtes lus 64 à la fois en vecteurs, avant de former les groupes | 1,003 à 1,016 sur 4 extraits | la plupart des rangées ont peu d'arêtes : le travail fixe par rangée coûte plus que la boucle par groupe | |
| M5, rangées sans arête sautées et tailles réunies par quatre avant de former les groupes | 1,000 à 1,004 sur 6 extraits, pour 0,1 à 0,4 % d'instructions en moins | le test de rangée vide est mal prédit ; sans lui, 1,000 à 1,007. Trouver les arêtes prend 1,5 à 5,4 % du temps, contre 6 à 16 % pour tout le déblocage | des masques d'arêtes écrits à la lecture des blocs, mais dav1d y passe aussi près de 3 % sur le même extrait |

### CDEF

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| Sur place, avec une fenêtre d'une ligne de blocs (`cdef-lr-04`) | 0 ; -2,6 % à 10 threads, non confirmé | dépassé : les filtres sont maintenant dans l'image | |
| Direction bloc par bloc, chargements en diagonale | plus lent | 8 blocs côte à côte sont meilleurs | |
| Lignes de chroma 4×4 écrites à part | 0 | | |
| Fenêtre bornée ; listes de blocs | 0,995 à 1,011 ; 1,000 à 1,012 | | |
| Recherche des blocs et copie des bords réécrites | 0,997 ± 0,004 | le `+3` à `+15 %` mesuré d'abord sur quatre vidéos venait sans doute du placement du code : il disparaît sur la moyenne de six placements | |
| Recherche des blocs sans branches | 0,998 ± 0,003 | dans le bruit | les indicateurs `skip` changent de disposition |
| x86-64, voisins de même poids additionnés avant la multiplication | photos 0,994, vidéos 1,02 ; +2 % d'instructions sur M5 | | |
| x86-64, les deux boucles des voisins en une seule | photos 1,000, vidéos 0,987 ± 0,029 ; +0,2 % d'instructions sur M5 | dans le bruit | mesure x86 plus stable |
| Filtrer juste derrière le décodage, une rangée de superblocs à la fois (1 thread) | 1,009 | non cherchée : le cache du M5 contient sans doute déjà l'image | x86-64 ou 4K |
| x86-64, poids en additions choisis par un masque d'octets | photos 1,08, vidéos 1,21 | LLVM passe un filtre en scalaire : 40 317 instructions au lieu de 2 495 | fait le 29 décembre 2026 avec un choix par `min` |
| M5, voisins de même poids additionnés avant la multiplication, et masque des blocs, seuls | 0,998 sur 5 vidéos | CDEF ne prend que 1,5 % du temps d'une vidéo | gardé le 29 décembre 2026 avec d'autres changements (contextes en masques, tampons réutilisés) : 0,990 ensemble |
| M5, filtre primaire ou mixte avec une seule somme signée | vidéos -0,4 à +5,9 %, photo à qualité 20 +4,9 à +10,5 % (trois fins différentes) | LLVM repasse en scalaire ou en 32 bits pour l'arrondi final ; dans le filtre mixte, il défait la boucle | la même forme est gardée pour les blocs qui n'ont que le secondaire : -0,3 à -1,0 % (30 décembre 2026) |
| M5, poids multipliés dans la somme signée du filtre primaire, `min` et `max` dans leur boucle | +19 à +193 % | code scalaire | |
| Le même, `min` et `max` dans la boucle des voisins | +2,3 % sur `h2`, +7,3 % sur la photo | 157 instructions au lieu de 152 | |

### Restauration

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| Unités en tuiles de 64 de large (`cdef-lr-03`) | perte sur les photos restaurées | | |
| Anneau de lignes pour Wiener ; rangée par rangée sur 1 thread | 1,000 ; 1,004 | | |
| Tampons réutilisés d'une rangée à l'autre | 1,002 | | |

### Grain

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| Indices lus par mots de 64 bits | 8 bits +6 %, 16 bits -2 % | non cherchée | une version par profondeur vaut son code |
| M5, grain calculé bloc par bloc sans allocation | 0,973 sur la seule vidéo avec du grain sur 14, soit 0,998 en moyenne | trop peu de vidéos en ont | fait le 30 décembre 2026 : grain ajouté en une passe (0,985), modèles de grain quatre nombres à la fois (0,983) |
| M5, grain écrit sans copier d'abord l'image | +0,5 % sur la même vidéo | mémoire neuve à chaque image et deux fois plus de données en cache | l'image rendue peut être réutilisée |
| M5, moyennes de luma partagées par les deux plans de chroma | 0,9985 sur la même vidéo | il reste une lecture de table par échantillon | |

### Threads

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| `pipeline-05` | gain non confirmé au second essai | bruit | |
| `decode_ahead` pour les images fixes | 1,49 contre 1,09 fois dav1d | | |
| Filtres avant les tuiles, tuiles dans l'ordre, répartition selon la vitesse des cœurs, lots plus gros | 0 | | |
| Peindre dès 2 superblocs à 10 threads | +4 à +10 % sur certains flux | | |
| Peindre avant de lire les autres tuiles (vidéo) | 0 à 2 et 4 threads, +2 % à 10 | | |
| Moins de threads pour toutes les images inter à tuiles | 1080p à 2 colonnes plus lent | limite gardée pour les petites images | |
| Lire d'abord les symboles que les images suivantes attendent, pour toutes les images | 4 threads -1,5 %, mais 3 à 8 Mo de plus | chaque image lue garde ses symboles en mémoire ; limité au nombre de threads moins un | |
| M5, prédictions en attente sur 20 octets au lieu de 128 | 1,000 à 4 threads, 1,004 à 10 | la mémoire de pointe baisse, la vitesse non ; gardé pour la mémoire | |
| Rangées décalées de 8 lignes | 0, simulé seulement | le filtrage dans n'importe quel ordre suffit | |

### Mémoire et copies

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| Réutiliser aussi `uv_modes`, `tx_sizes`, `lf_levels` et `lf_sizes` d'une image à l'autre | 1,004 ± 0,011, jusqu'à 1,4 Mo de plus | les plans et `units`, eux, sont réutilisés sur 1 thread (0,992 ± 0,006) ; un premier essai avait donné 0 | fait le 29 décembre 2026 avec d'autres changements, voir CDEF |
| Tampons par bande ou réserve de tampons | 111 Mo sur la photo de 21 Mpx, contre 75 | macOS garde les blocs libérés | autre système que macOS |
| Tasser les lignes de l'image sur 1 thread | +2 à +4 % | | |
| Éviter la copie de la dernière image d'un flux non marqué fixe | 0 | | |
| Opérations en attente plus petites | 1,003 | | |
| État des blocs glissant pour les images inter | 1,003 | | |
| Image montrée rendue sans copie (borne haute, essai non correct ; puis prêtée à une fonction, essai correct) | x86-64 0,998 ± 0,010, M5 0,99 ; prêtée, M5 0,988 à 0,998 sur 7 vidéos | il faudrait une nouvelle fonction publique | un appelant qui n'a pas besoin de garder l'image |
| x86-64, tableaux effacés à chaque image | environ 0,15 % à gagner, non essayé | callgrind en montre 3 à 5 %, mais il compte chaque octet de `rep stosb` comme une instruction | |

### Conversion des couleurs

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| `row_terms` en une passe (`color-02`) ; boucle 4:4:4 fusionnée (`color-03`) | -0,4 %, +2,2 % à 10 threads ; dans le bruit | | |
| Produit de la luminance en 16 bits dans la boucle par ligne (2026-12-31) | M5 0 | | |
| Lignes converties par blocs de 16 ou 32 pixels, sur M5 (2026-12-31) | +11 à +36 % | LLVM vectorise mieux la boucle entière pour ARM | gardé sur x86-64 sans AVX2 : -5 à -7 % sur la lecture entière |
| Couleurs agrandies par groupes de 4, par blocs, ou en deux boucles (milieux, puis mélange) (2026-12-31) | M5 +3 à +9 %, +43 à +58 %, +2 à +4 % | sur x86-64, LLVM n'écrit plus de vecteurs dans les deux premiers cas, et des vecteurs de 2 valeurs dans la boucle actuelle | fait le soir même : échantillons agrandis sur 16 bits avant les facteurs, 2 lignes au lieu de 3 |
| Image convertie par 16 lignes dans un petit tampon, puis ajoutées, pour ne pas effacer la mémoire avant (2026-12-31) | 0 à +1,6 % sur les vidéos (M5, 1 thread) ; +20 % en 16 bits sur la conversion seule | la copie coûte autant que l'effacement | |
| Pixels par blocs de 8, 16, 64 ou 128 au lieu de 32 (x86-64 sans AVX2) (2026-12-31) | 64 et 128 : +43 à +91 % sur la conversion ; 8 et 16 : moins de vecteurs, non chronométrés | à 64, LLVM garde des boucles, mais elles sont bien plus lentes | |
| Image de sortie effacée par petits groupes de lignes, juste avant de les écrire, sur 1 thread (2026-12-31) | Linux -3 %, M5 0 à +1 % | macOS donne de la mémoire déjà effacée | 30 lignes de plus, non gardé |

## AV1, encodeur

Taille : moyenne de quatre mesures à qualité égale (SSIM, SSIMULACRA2, PSNR de la luminance, RGB) sur 28 photos de réglage, `Medium`, 4:2:0. Calculs : instructions sur 1 thread. Essais du 29 décembre 2026.

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| S'arrêter au bloc entier dès que son erreur est faible (0,005, 0,015 ou 0,05 fois le carré du pas) | taille +2,5, +8,4 ou +16 % ; calculs -11, -35 ou -65 % | l'erreur seule ne dit pas ce que quatre quarts gagneraient en bits | |
| Abandonner les quarts dès que leur coût extrapolé dépasse 1,2 ou 1,05 fois celui du bloc entier | taille +2,3 ou +5,0 % ; calculs -12 ou -29 % | les quatre quarts d'un bloc sont trop différents | |
| Ne pas essayer le bloc entier de 64×64, 32×32 ou 16×16 quand sa variance est grande | taille 0 à +0,1 % ; calculs -0 à -3 % | ces blocs s'arrêtent déjà à leur premier essai | |
| Seuil d'arrêt d'un bloc vide doublé | 0 | | |
| 7 modes de luminance au lieu de 13 ; 5 modes | taille +2,0 ou +3,7 % ; calculs -9 ou -15 % | | |
| Sans les angles des modes ; seulement ±2 | taille +2,7 ou +0,6 % ; calculs -7 ou -3 % | | |
| Sans le second mode candidat ; sans matrices de quantification | taille +0,1 ou +0,2 % ; calculs -1 % | | |
| Sans treillis ; sans essai de l'ADST | taille +2,6 ou +0,6 % ; calculs -8 ou -5 % | | |
| Demi-blocs avec le mode du bloc entier et `DC_PRED` seuls | taille +0,35 % ; calculs -7 % | pas mieux que d'essayer moins de demi-blocs | |
| Hadamard du SATD par blocs de 8×4 (tableaux de 8, `from_fn`, `map` de tableaux) | temps total +1 à +9 % | `map` n'est pas intégrée, et LLVM ne garde pas de vecteurs entiers | non : la forme par lignes entières, sur 16 bits, est 1,5 à 2 fois plus rapide que l'ancienne |

## HEIC, décodeur

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| Prédiction intra en 16 bits, 4 variantes | 0 à +4 % | non cherchée | fait le 27 décembre 2026 : en `u16` jusqu'à 10 bits, voisins et lissage compris |
| Référence lue par 4 | 0,5 %, dans le bruit | | testeur de placement disponible |
| Conversion des couleurs réécrite | 0 | | |
| Conversion des couleurs découpée en fonctions de ligne | +5,6 % | | |
| Transformées écrites en boucles, 4 voies | +4,6 % | | |
| Planar à taille constante | +2,4 % ; 0 avec AVX2 | | |
| Entrées des transformées réduites à `i16` au chargement, pour `pmaddwd` (x86-64) | 0 | perdu en passant par les tableaux de la pile | fait le 27 décembre 2026 : module `pairs`, huit coefficients par noyau, chacun hors ligne |
| AVX2 pour les bords verticaux de luminance (x86-64) | +12 % sur cette étape | les échantillons y sont transposés | |
| AVX2 pour le filtre de contours des couleurs et le lissage des références (x86-64) | 0 | | |
| Transformées à 8 voies avec AVX2 (x86-64) | -1,5 % sur q50, mais +4 % sur M5 | la forme en boucles perd sur ARM | deux versions du code acceptées |
| Couleurs arrondies à 16 bits avant les pixels (x86-64) | -2 % sur q20 et 0 sur q90 lors de l'essai ; 0 sur M5 | 45 lignes et une deuxième boucle pour si peu | |
| AVX2 choisi à l'exécution avec `multiversion` 0.9.2 (x86-64, PR 101) | écriture -30 à -51 %, lecture -7 à -21 %, mais la lecture perd 1 % sans AVX2 | la macro écrit de l'`unsafe` dans nos crates | jamais avec elle : dépendance refusée le 24 décembre 2026 ; à refaire si Rust le permet sans `unsafe` |
| `fearless_simd` 0.5.0 au lieu de `multiversion`, pour n'avoir aucun `unsafe` chez nous (x86-64) | +2 à +3 % sur les HEIC, +1 à +2,5 % sans AVX2, +4 % sur q20 avec un M5 | une fermeture perd la garantie que ses références ne se recouvrent pas | jamais : dépendance refusée le 24 décembre 2026 |
| Attente active entre threads (`wavefront.rs`) | 4 threads -4 %, 10 threads 0, une photo +3 à +5 % | à 4 threads, la photo q20 atteint déjà le débit maximal du Mac | |
| Filtre de contours des couleurs par blocs de 8 lignes, avec des vecteurs (6 variantes) | +1 à +8 % sur l'image ; les deux dernières +1,5 % sur M5 et +2 % sur x86-64 | presque chaque bloc a ses propres seuils : les réunir coûte plus que le filtre, même réduit à 42 instructions | |
| Le même par lignes entières, sans condition | bords verticaux deux fois plus lents en 4:4:4 ; bords horizontaux plus rapides, mais 0 sur l'image | les échantillons des bords verticaux sont rassemblés un par un | |
| Filtres de luminance sans branche : le fort et le normal calculés, puis choisis | +25 à +80 % sur ces étapes | la plupart des blocs n'ont besoin que d'un des deux | |
| Forces des contours calculées par lignes entières | 0 à +1 % | il faut les relire une par une | |
| Blocs de luminance lus et écrits sans `chunks` ; décision prise avant la copie | +3 à +5 % sur q20 | LLVM range alors le bloc valeur par valeur au lieu de garder des vecteurs | SIMD explicite permis |
| Transposition 8×8 des bords verticaux dans sa propre fonction, 5 formes (`zip` en trois tours, `st4` puis assemblage) | +1 à +4 % sur q20, même avec 3 % d'instructions en moins | LLVM défait les `zip` ; avec `st4`, de petites écritures sont relues d'un bloc | SIMD explicite permis |
| Transposition 8×8 des bords verticaux dans des entiers de 64 bits | M5 +2 %, dont +4 % sur q20 ; x86-64 +43 % d'instructions sur cette étape | LLVM passe des vecteurs aux registres entiers | |
| Voisins de la prédiction intra lus avec `step_by` et `skip` | M5 +2,4 % | des boucles par indice donnent -1 % | |
| Prédictions horizontales transposées par carrés de 8×8, sur M5 | +1,4 %, dont +3,3 % sur q20 | la boucle simple y est déjà rapide ; gardé sur x86-64 : -3 % sur q20 | |
| Remise à l'échelle des coefficients par produits de 16 bits | -0,4 % d'instructions sur x86-64, dans le bruit partout | les bornes coûtent plus que le produit | |
| Filtres de luminance appliqués à un emplacement à la fois, en noyaux à part (x86-64) | -13 % de l'étape sur x86-64, +3 % sur M5 | | fait le 27 décembre 2026 : par paquets de 32 emplacements |
| Filtres de contours : marques lues 8 par 8, chemin simple à part, bandes de 16 ou 32 lignes, couleurs par 2 échantillons | 0 à -1 % | | |
| Rangées qui attendent 4 ou 8 blocs d'avance au lieu d'un, à 4 threads | +4 % et +31 % | les threads s'attendent | |
| Bords entre rangées filtrés après toutes les rangées, ou attente avant de filtrer | jusqu'à +19 % | les échantillons sont sortis du cache | |
| Une seule image à 1 thread par le chemin des rangées parallèles | +2,7 % | rangées décodées à part puis recopiées | fait autrement le 27 décembre 2026 : les filtres suivent les rangées (`FilteredRows`) |
| Filtres rangée par rangée, mais après le décodage de toute l'image | +4 % sur M5, +8 % sur x86-64 ; en partie dû à une mémoire non réutilisée | seul le décodage garde les échantillons dans le cache | |
| Couleurs filtrées par bandes de 32 lignes, au lieu de 64, derrière le décodage | 0 ; +0,5 à +1 % sur 8 Mpx (x86-64) | | |
| Grilles des blocs mises à zéro rangée par rangée | +0,4 % ; 0 à +1,4 % sur 8 Mpx (x86-64) | | |
| Espace de travail réutilisé, donc sans rien remettre à zéro (borne haute) | -0,8 % sur x86-64 | | |
| SAO : copie des seuls blocs à filtrer, 8 à 90 % de la rangée | M5 0, x86-64 +1,6 % | la copie d'un bloc suit l'image en colonne, celle d'une rangée la suit dans l'ordre de la mémoire | |
| SAO par lignes, avec deux lignes gardées | M5 0, x86-64 +1 % | | |
| Coefficients et résidu en 16 bits jusqu'à l'image | M5 +0,5 à +0,8 %, x86-64 -0,4 % | | |
| Coefficients d'un sous-bloc écrits par groupes de 4, zéros compris | +0,8 % | | |
| Remise à zéro des coefficients par longueurs connues | 0 | | |
| CABAC avec un bit marqueur au lieu d'un compteur, tables et états regroupés (x86-64) | -20 millions d'instructions sur 233, mais -0,4 % ; M5 +0,5 % | le temps est dans les attentes, pas dans les instructions | |
| CABAC : décalage du symbole probable tiré du bit de poids fort | M5 +0,2 %, x86-64 0 à +1 % | | |
| Drapeaux des coefficients lus par une fonction hors ligne | -17 % de défauts du cache d'instructions, mais M5 +0,2 % et x86-64 -0,3 % | ce cache n'est pas ce qui freine | |
| Blocs lus par lots de 2048 coefficients, puis décodés ensemble | deux fois moins de défauts du cache d'instructions ; x86-64 q50 -2,3 %, q20 +1,4 %, M5 +1,6 % | les coefficients passent par la mémoire | |
| Blocs 4×4 prédits dans des entiers de 64 bits, sans passer par la mémoire | 0 sur M5 et x86-64 | les lectures en attente évitées ne sont pas sur le chemin le plus long | fait le 27 décembre 2026 : q50 -3 % une fois le bloc décodé entier à part, résidu et marques compris |
| Planar par taille, sommes par colonne | -4 millions d'instructions, mais M5 +0,6 %, x86-64 +1,3 % | | |
| Voisins du dessus écrits 8 à la fois | 0 | | |
| Marques de tranche posées par bloc de 64 au lieu de chaque unité de codage, dans les images intra | M5 -0,3 %, x86-64 +0,7 % (q20 +1,5 %) | | fait le 27 décembre 2026, sans marques du tout : l'ordre des blocs dit lesquels sont décodés, -2 à -3 % sur x86-64 |
| `TransformBlock` passé par valeur à une fonction hors ligne | 0 | | fait le 27 décembre 2026 : la fonction est en ligne |
| Options de LLVM (x86-64) : `-inline-threshold` à 50 ou 120, `unroll-threshold`, `opt-level=2` | +0,9 à +2,7 %, +2,2 %, +52 % | | |
| Tout le code compilé pour AVX2 (x86-64) | -1 % seulement | | |
| SAO ligne par ligne, avec deux lignes de copie au lieu de la rangée de blocs | M5 0, x86-64 +0,2 % | la copie de la rangée reste dans le cache de niveau 2 | |
| Prédiction intra aiguillée une seule fois par taille (une fonction par taille, étapes intégrées) | M5 +1,3 % (q20 +2,6 %), x86-64 +1,8 % (q20 +4 %) | le processeur prévoit déjà ces choix ; le code est quatre fois plus gros | |
| Blocs 4×4 aiguillés avant `transform_block_impl` | M5 -0,2 %, x86-64 +0,4 % | | fait le 27 décembre 2026 avec `near_sides` en ligne : -0,4 à -0,6 % sur x86-64 |
| Blocs 4×4 angulaires sans branches (direction, signe, voisins) | M5 0, x86-64 q50 +0,7 % | | |
| `near_sides` en indices d'unités au lieu de positions | M5 +0,4 %, x86-64 +0,7 % | même nombre d'instructions | |
| DCT de 8 et plus : sommes de 4 coefficients au lieu de 8 quand les autres sont nuls (x86-64) | +5,6 % | LLVM n'écrit plus `pmaddwd` ; en l'y forçant, 106 instructions au lieu de 126 seulement | |
| DST 4×4 en vecteurs (x86-64) | 630 instructions au lieu de 322 | LLVM ne retrouve pas `pmaddwd` ni `packssdw` | fait le 27 décembre 2026 : -3 à -4 %, la passe hors ligne et tournée par paires donne `pmaddwd` |
| Plans agrandis rangée par rangée sur macOS aussi | M5 +0,4 % (q20 +0,6 %) | macOS donne de la mémoire déjà effacée | |
| Mémoire neuve des plans remplie de 0 au lieu du gris (x86-64) | AMD -0,5 %, Intel +0,3 % | le coût est de toucher la mémoire, pas d'écrire | |
| Grilles des filtres inutiles aux images intra allouées seulement quand un bloc s'en sert (x86-64) | AMD 0 à -0,7 %, Intel -0,2 à -0,4 % | 5 octets par bloc de 4×4, peu de pages | la mémoire compte plus que le code en plus |
| Somme des blocs rangée en colonnes avec un décalage variable (x86-64) | 0 | LLVM n'écrit plus de vecteurs : il faut une constante | |
| Remplissage des grilles par boucles de longueur fixe (x86-64) | AMD -0,25 %, Intel +0,1 % | | |
| `near_sides` simplifié et en ligne, avec les marques (x86-64) | AMD +0,7 %, Intel +1,2 % | | fait le 27 décembre 2026, sans les marques |
| SAO d'un bloc hors ligne, avec largeurs connues (x86-64) | 0 | ffmpeg y a de l'AVX2 | |
| `add_products` avec moins de masques, `store_columns` par trois `zip` ou par `black_box` (x86-64) | code plus long | LLVM perd `pmaddwd` ou les paires | |
| Sortir de `Parser` le prédicteur de palette et les drapeaux de SCC (2026-12-30) | 0 instruction gagnée sur x86-64 : `residual_coding` en fait toujours 1 % de plus qu'avant SCC | son code n'a pas changé : le compilateur range autrement ses registres | le compilateur change |

### Vidéos (images P et B)

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| Blocs sans filtre ni poids copiés directement depuis la référence | 1,00 sur 3 vidéos (0,99 à 1,006) | ils passaient déjà par deux boucles vectorisées très courtes | des vidéos presque immobiles |
| Moyenne des prédictions par paquets de 8 (`as_chunks`) au lieu d'une boucle sur la ligne | 1,005, 1,03 et 1,018 sur 3 vidéos | non cherchée | |
| Plusieurs images à la fois au lieu des groupes d'images, pour les petites vidéos (2026-12-31) | 480x270 : +10 à +20 % ; 176x144 : +45 à +98 % | les images d'un groupe s'attendent, et chacune est vite décodée ; 4 à 6 fois moins de mémoire en 480x270 | la mémoire compte plus que le temps |
| Poids des prédictions appliqués par bandes de 16, 8 ou 4 colonnes, après l'interpolation (2026-12-31) | +4 à +10 % avec une fermeture, 0 à +3 % avec un tableau | la boucle par ligne était déjà vectorisée | fait autrement le même jour : interpolation et poids dans la même boucle, -7 % |
| Boucles d'interpolation intégrées dans une grande fonction (2026-12-31) | 0 à +8 % | LLVM ne vectorise plus tout et range les coefficients sur la pile ; `array::map` et les fermetures n'y sont pas intégrés | une fonction hors ligne par largeur, sens et sortie : c'est ce qui est en place |
| Blocs de 4 et 2 colonnes par groupes de lignes, pour remplir des vecteurs de 8 (2026-12-31) | trois fois plus lent sur ces boucles | les valeurs sont rassemblées une par une | |
| Coefficients des filtres d'interpolation passés par référence, au lieu d'un registre (2026-12-31) | -10 à -20 % sur les boucles seules, mais 0 sur les vidéos (M5) ; filtres à 4 coefficients +100 % | en 8 coefficients, les boucles pèsent trop peu ; en 4, LLVM ne vectorise plus | |
| Poids explicites lus dans la table pour chaque plan, au lieu d'une copie par bloc (2026-12-31) | +0,3 à +1,5 % | non cherchée | |
| Mémoire des images dont plus rien ne dépend donnée aux suivantes, sur x86-64 (2026-12-31) | 0 | non cherchée ; sur M5, -0,1 à -0,8 % | gardé pour M5 |
| M5, 10 bits : filtres d'interpolation en 16 bits au lieu de 32 (2026-12-31) | +12 % en 4K, +26 % en 4:4:4 | `smlal` additionne en 32 bits aussi vite | x86-64 le fait : -24 à -27 % |
| x86-64, second filtre : valeurs des coefficients égaux additionnées d'avance, puis `pmaddwd` (2026-12-31) | +2 à +4 % | LLVM fait ces additions une par une | fait autrement le même jour : -1 à -4 %, tout en 16 bits |
| x86-64, 8 bits : échantillons pairs et impairs séparés par un masque, au lieu de `punpcklbw`, dont Intel ne fait qu'un par cycle (2026-12-31) | +2 à +5 % | LLVM défait la séparation ou relit les sommes à cheval sur deux écritures | une façon d'entrelacer deux vecteurs sans passer par la mémoire |
| x86-64, 8 bits : lignes passées une fois en 16 bits avant le filtre vertical (2026-12-31) | -2, 0 et +0,4 % sur 3 vidéos | non cherchée | |
| SAO par 16 lignes au lieu d'une rangée de blocs, qui fait 490 Ko en 4K 10 bits (2026-12-31) | x86-64 0, M5 +0,5 % | non cherchée | |
| Premier et dernier échantillon de chaque ligne de référence lus avant les filtres, pour attendre la mémoire une seule fois (2026-12-31) | x86-64 0 à +2 %, M5 +0,6 à +5 % | le processeur le fait déjà ; filtrer deux fois montre qu'un tiers du temps est de l'attente | une instruction de préchargement sans `unsafe` |
| Une fonction par filtre de luminance, dont le compilateur connaît les coefficients (2026-12-31) | M5 +7 à +11 % ; x86-64 0 à -0,5 % | sur x86-64, 4 fois moins de multiplications et 20 % d'instructions en moins, qui ne coûtaient rien | |
| 20 ou 30 images en vol au lieu de 15 pour 10 threads (2026-12-31) | 0, mémoire +20 et +60 % | les threads sont déjà occupés à 8 ou 9 sur 10 | |
| Lignes finies publiées par 32 au lieu de 64 (2026-12-31) | +2 à +4 % à 10 threads | les filtres en finissent 64 à la fois ; plus de réveils | des CTB de 16 ou 32 |
| Mémoire des bandes d'une image finie reprise par les suivantes (2026-12-31) | 0 sur 4 vidéos à 4 et 10 threads, mémoire +2 à +11 % | le temps du système (3 à 6 % à 10 threads) vient des images rendues, pas des bandes | fait le même jour pour toute la mémoire des images : 0 sur M5, mais jusqu'à -20 % à 8 threads sur Linux, où chaque page rendue au système se paie |
| 4K : 134 millions de pixels en vol au lieu de 100 (2026-12-31) | -3 % à 10 threads par `decode_sequence`, mémoire +85 à +190 Mo | les threads sont déjà presque tous occupés | la vitesse compte plus que la mémoire |
| Bandes d'une image réunies en une image entière avant la conversion en RGB (2026-12-31) | M5 +3 à +5 % à 4 et 10 threads, x86-64 +10 % en 4:4:4 à 8 threads | une copie de plus de chaque image | gardé seulement pour qui demande l'image entière ; sinon les lignes sont prêtées où elles sont |
| x86-64 compilé pour AVX2 : transformées par le chemin d'ARM au lieu de `pairs` (2026-12-31) | 0 à +1 % | LLVM réunit deux groupes de 4 valeurs dans `add_products`, deux fois plus lent qu'en SSE2 (5 % du temps au lieu de 2,6), mais les produits de 32 bits de l'autre chemin coûtent autant ; ces binaires ne gagnent que 1 à 3 % sur ceux par défaut | une passe sur 8 colonnes, si des utilisateurs compilent pour AVX2 |
| x86-64, interpolation par paires : facteurs relus à chaque ligne au lieu d'être préparés avant la boucle (2026-12-31) | 50 instructions de moins par bloc, 14 de plus par ligne : non chronométré | LLVM sépare les facteurs, puis les réunit deux fois avant la boucle, et les remet dans l'ordre à chaque tour quand on les lui cache | une forme sans remise en ordre : 0,4 % d'une vidéo au mieux |

## HEIC, encodeur

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| Transformées 16×16 par lignes entières (x86-64) | 0 à +1 % ; +70 % sur cette étape avec un M5 | seules les transformées 32×32 y gagnent, sur M5 | |
| Niveaux d'un bloc remis à l'échelle dans une seule boucle | 0 sur x86-64 ; 0,994 à 0,997 sur M5 | dans le bruit | |
| Transformée de Hadamard par colonnes | plus lent | non cherchée | |
| Borne de quantification plus serrée ; niveaux sans branches | 0 | | |
| Attente active avant d'endormir un thread | 0 | le temps des images unies est séquentiel | |
| Thread bloqué qui prend une autre ligne | pas codé | à 10 threads, on est à 13 % du débit maximal du Mac ; à 4, à 2 % | |
| `interpolate` appelée une seule fois sur une tranche réunie | M5 : `Fast` +4,3 %, `Medium` +6,3 % ; perte aussi sur x86-64 | non cherchée | |
| Transformée par lignes entières en 16×16, sur M5 | +70 % | bonne pour le 32×32 seulement | |
| `pmaddwd` par lignes appariées à la main (x86-64) | plus lent | LLVM ne le trouve pas | oui : le module `pairs` de `heifer-av1-dec/src/motion.rs` a trouvé une forme que LLVM garde |
| `Slow` avec les 35 directions | taille -0,9 %, calculs +60 % | | |
| Poids plus forts sur les zones lisses | jusqu'à +8 % de taille à luminance égale sur les photos | | |
| Réglages du choix des coefficients | aucun gain, 1,7 fois plus lent | | |
| Blocs de 64×64 dans `Medium` ; poids fixe de la chroma | 0 sur les photos ; pas d'aide | | |
| Baisser la qualité des couleurs pour les images de synthèse | pas fait | le retard ne vient que du SSIM de la luminance seule ; avec les couleurs, heifer est 14 à 24 % plus petit | |
| Matrices de quantification par défaut du HEVC, mesurées avec x265 `slow` | SSIM +1,0 %, SSIMULACRA2 -0,3 % | | |
| Un QP par bloc de 16×16 au lieu de 32×32 (ancien moteur) | SSIM -0,2 %, SSIMULACRA2 +0,8 %, PSNR +2 % | les poids par bloc de 8×8 font déjà ce travail | |
| Force du QP adaptatif et des poids, λ, coût des bits de chroma, QP de chroma ±1, coût du SAO dans `Medium`, balayés sur 36 images | une mesure gagne ce qu'une autre perd | déjà à l'optimum | une autre mesure de qualité |
| Probabilités rafraîchies à l'intérieur d'un bloc de 32×32 pendant la recherche | 0, temps +5 % | celles du début du bloc suffisent | |
| Deuxième mode essayé avec les transformées coupées (`Slow`) | taille -0,1 %, temps +2 % | | |
| `Slow` avec les 35 modes comparés en entier | taille -0,1 % par rapport à 8 modes, temps environ doublé | | |
| β du filtre anti-blocs abaissé, ou tC de 3 crans et plus | SSIM +0,1 à +0,6 % | seul tC abaissé de 2 gagne : gardé, sauf dans `Fastest` (sans SAO, 0) | |
| Chroma plus fine en 4:2:0 (décalage du QP de -1 à -6) | SSIMULACRA2 -0,5 % au mieux, SSIM +1 à +8 % | l'avance de hpvca en SSIMULACRA2 ne vient pas des couleurs, mais du poids des erreurs par fréquence, repris depuis | |
| QP adaptatif plus fort ou plus faible (1,0 à 2,8 au lieu de 1,6), `SPREAD` 0,08 ou 0,22, bit de chroma à 95 ou 125 % | dans le bruit, ou ce qu'une mesure gagne, l'autre le perd | déjà au bon endroit, avec ou sans poids par fréquence | |
| Poids par fréquence plus marqués (`exp(-0,3 r)`, `exp(-0,6 r)`) | SSIMULACRA2 -1,5 à -2,5 % de plus, SSIM +2 à +7 % | un choix entre les mesures, pas un gain | l'œil est préféré au SSIM |
| Poids par fréquence dans le choix du signe caché | 0,0 à -0,1 % | | |
| 4:4:4 : chroma plus grossière (+2, +4) | SSIM -1,8 et -3,5 %, SSIMULACRA2 +1,6 et +3,4 %, ColorVideoVDP -0,4 % | un déplacement entre luma et couleurs | |

## PNG, décodeur

Mesurer sur des fichiers écrits par libpng, `png` ou `oxipng`. Des images enregistrées par Pillow au niveau 1 n'ont que des codes fixes et ne disent rien des vrais fichiers.

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| Filtres défaits sur 4 lignes à la fois, au lieu de 16 | 5,2 cycles par pixel au lieu de 4 à 5, 7,3 quand les filtres sont mélangés | trop peu de pixels par vecteur | |
| 8 lignes en deux groupes de 4 | 8,5 cycles par pixel dans le décodeur, contre 4,1 à 5,0 en essai isolé | LLVM revient au code sans vecteurs | |
| 32 lignes à la fois | 3,1 à 3,6 en essai isolé, 0 dans le décodeur | sort du cache | |
| Deflate : deux littéraux par entrée dans tous les blocs | 1,05 à 1,28 là où peu de codes tiennent à deux dans 11 bits | table plus chère à remplir | gardé seulement où les longueurs des codes disent que ça paie |
| Les mêmes choisis selon la part de littéraux | TIFF sans prédicteur : +7 à +14 % | cette part ne dit pas si deux codes tiennent | |
| Deflate : 9 bits pour les distances | 1,00 à 1,01 | | |
| Tables : sans branche sur les symboles absents, chemin court pour les longueurs seules | 1,00 à 1,02 | | |
| Deuxième thread sous 2,36 Mo | jusqu'à 1,29 fois plus lent | le passage des morceaux coûte plus que le travail | |

## PNG, encodeur

| Essai | Effet | Pourquoi | À refaire si |
|---|---|---|---|
| `Fast` avec des chaînes de 4 positions | taille -2,8 %, 2,8 fois plus de cycles | | un réglage entre `Fast` et `Medium` est demandé |
| `Fast` : deux positions par case, ou deux tables (8 et 5 octets) | taille +0,1 et +1,3 %, plus lent | | |
| `Fast` : filtre choisi une ligne sur deux | taille +0,2 %, temps -2 % | | |
| `Medium` : prix fixe d'une correspondance (10, 12,5 ou 15 bits) | ce qui aide les photos gonfle les textures | le bon prix dépend de ce que les correspondances font gagner | |
| `Medium` : ce prix tiré du nombre de positions trouvées | photos +0,8 à +2 % | | |
| `Medium` : chaînes sur 4 octets au lieu de 5 | même taille, +15 % de cycles | | |
| `Medium` : profondeur doublée | taille -0,2 %, temps +34 % | | |
| `Medium` : aucune position sautée dans le bruit | photos : taille -0,1 %, 2,4 fois plus de cycles | | |
| `Slow` : 7 passes au lieu de 4 | taille -0,2 % | | |
| `Slow` : arbre de profondeur 256 au lieu de 64 | taille -0,1 % | | |
| `Slow` : correspondances trop chères écartées d'avance | temps -8 %, taille +0,15 % | | |
| `Slow` : une seule façon de filtrer au lieu de huit | taille +1,7 % | | |
| Palette rangée par couleurs voisines au lieu de la clarté | 4 images sur 13 plus petites (-6,6 % au mieux), 7 plus grosses (+53 % au pire) | | les deux ordres sont essayés et le meilleur gardé |
