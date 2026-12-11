# Fuzzing

`cargo-fuzz` (libFuzzer) sur `pdf-core`, `pdf-render` et `pdf-text` — la
surface d'attaque la plus exposée du projet, puisque n'importe quel fichier ouvert par l'utilisateur y
passe. `corpus/`/`artifacts/`/`target/` sont volontairement ignorés par git
(`.gitignore`) : un corpus exploré par libFuzzer grossit vite (dizaines de
Mo, majoritairement des variations binaires sans valeur documentaire) — voir
plus bas pour le reconstituer depuis le corpus de fixtures déjà versionné.

## Prérequis

`cargo-fuzz` nécessite un toolchain **nightly** (support de
`-Zsanitizer=address`, pas disponible sur stable) :

```sh
cargo install cargo-fuzz
rustup toolchain install nightly --profile minimal
```

## Cibles

- **`parse_document`** — `pdf_core::Document::open` sur des octets
  arbitraires, puis un balayage superficiel (nombre de pages, contenu de
  chaque page, table des matières). Couvre lexer/xref/parser/filtres/
  déchiffrement, sans le coût du rendu.
- **`render_document`** — comme `parse_document`, mais va jusqu'au rendu CPU
  (`pdf-render`, avec `/Rotate`) des deux premières pages : couvre en plus
  l'interpréteur de contenu, la résolution de polices et le décodage
  d'image. Plus lent, donc limité aux deux premières pages.
- **`extract_text`** — extraction de texte positionné (`pdf-text`) des trois
  premières pages, puis les requêtes de la visionneuse sur le résultat :
  caractère sous un point, mot, ligne, plage (y compris hors bornes),
  rectangles de surlignage, recherche. Nourrit aussi
  `normalize_for_search` des octets bruts.
- **`render_document_gpu`** (feature `gpu`, hors CI) — comme
  `render_document`, avec le back-end GPU (`pdf-render-gpu`). Couvre les
  panics propres au GPU (texture au-delà des limites du device, NaN/inf
  jusqu'au tessellateur ; AUDIT_2026-10-26.md #10/#14). Le device `wgpu`
  est négocié une seule fois par processus. Elle ne tourne pas en CI : les
  runners GitHub Actions n'exposent pas d'adaptateur `wgpu` utilisable, la
  cible n'y testerait rien (elle le signale au démarrage). À lancer à la
  main sur un Mac.

Aucune des deux cibles n'échoue sur un `Result::Err` — un PDF malformé doit
renvoyer une erreur propre, pas paniquer ; c'est la panique/le crash que
`cargo fuzz` détecte (`panic = "abort"` implicite sous libFuzzer).

## Lancer

```sh
# Seed initial depuis le corpus de fixtures déjà versionné (pdf-core/tests/fixtures) :
for target in parse_document render_document extract_text render_document_gpu; do
  mkdir -p "corpus/$target"
  cp ../pdf-core/tests/fixtures/*.pdf "corpus/$target/"
done

# Mêmes limites qu'en CI : 2 Go de RSS, 30 s par entrée.
LIMITS="-rss_limit_mb=2048 -timeout=30"
cargo +nightly fuzz run parse_document -- -max_total_time=300 $LIMITS
cargo +nightly fuzz run render_document -- -max_total_time=300 $LIMITS
cargo +nightly fuzz run extract_text -- -max_total_time=300 $LIMITS
cargo +nightly fuzz run --features gpu render_document_gpu -- -max_total_time=300 $LIMITS
```

Une entrée qui dépasse ces limites est enregistrée comme `oom-<hash>` ou
`timeout-<hash>` : c'est un déni de service à corriger au même titre qu'un
crash.

Un plantage écrit l'entrée dans `artifacts/<cible>/crash-<hash>` et affiche
la commande pour le reproduire/minimiser (`cargo fuzz tmin`).

## Bugs trouvés et corrigés (Sprint 56)

Les deux premières minutes de fuzzing (avant tout durcissement dédié) ont
trouvé deux plantages réels, tous deux des débordements arithmétiques
détectés par les assertions de débordement (actives sous `cargo fuzz`, et
déjà sous n'importe quel build `dev` standard de ce workspace) :

- **`pdf-core::filters::ascii85_decode`** — un octet hors de la plage
  ASCII85 valide (`'!'..='u'`, 33..=117) qui n'était ni espace, ni `~`, ni
  `z` faisait paniquer `b - 33` (`attempt to subtract with overflow`).
  Corrigé : renvoie une erreur propre, comme `ascii_hex_decode` le fait déjà
  pour un chiffre hexadécimal invalide. Régression :
  `pdf-core/src/filters.rs::ascii85_decode_rejects_byte_below_valid_range_instead_of_panicking`.
- **`pdf-core::parser::parse_stream_body`** — un `/Length` négatif faisait
  déborder `*n as usize` (enroulé vers un nombre énorme) puis
  `pos + len` (`attempt to add with overflow`). Corrigé : un `/Length`
  négatif est traité comme absent (repli sur la recherche littérale de
  `endstream`, même chemin que pour une référence indirecte non résolue) ;
  `pos.saturating_add(len)` en défense en profondeur pour le cas positif
  mais absurdement grand. Régression :
  `pdf-core/src/parser.rs::negative_length_falls_back_to_endstream_search_instead_of_panicking`.

Aucun autre plantage trouvé sur ~260 000 exécutions cumulées après ces deux
correctifs.

## En CI

Le job `fuzz` de `.github/workflows/ci.yml` tourne chaque lundi (et à la
demande, `workflow_dispatch`) : 10 min sur `parse_document`, 5 min sur
`render_document` et `extract_text`, avec les limites ci-dessus. Le corpus
est amorcé depuis les fixtures, puis conservé d'une semaine sur l'autre via
le cache GitHub Actions. Un crash fait échouer le run, et le contenu de
`artifacts/` est archivé (artefact `fuzz-artifacts-<run>`) pour le rejouer
en local :

```sh
cargo +nightly fuzz run <cible> artifacts/<cible>/crash-<hash>
```

Sur chaque push/PR, le job `linux` vérifie seulement que le harnais compile
(`cargo check --manifest-path fuzz/Cargo.toml --bins --features gpu`).

## Non fait

- **Fuzzing continu hors GitHub** (OSS-Fuzz) : seulement le run hebdomadaire.
- **Cible dédiée à l'édition** (`pdf-edit`) : seule la lecture (`pdf-core`)
  est fuzzée pour l'instant — l'édition part toujours d'un document déjà
  ouvert avec succès, surface d'attaque nettement plus restreinte.
