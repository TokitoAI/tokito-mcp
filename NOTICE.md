# Third-party content notice

The catalog served by this service (`symbols.sqlite`) contains symbol data from the libraries below. Their exact commits are pinned in [`crates/pack/sources.json`](https://github.com/TokitoAI/tokito-mcp/blob/main/crates/pack/sources.json). The served manifest (`/v1/manifest`) lists the same sources, and every symbol names its own source, commit, licence and attribution in `origin`.

**The data is modified.** When the catalog is built, each symbol is converted from the KiCad `.kicad_sym` format to Tokito's own body format, search keywords are added to generic connectors, and the result is packed into an SQLite file. The date of the modification is `generated_at` in the manifest. Changes specific to one library are listed with it.

Each library stays under its own licence, stated below. Putting them in one file does not place one library's data under another library's licence. All of the data is provided without warranty of any kind, as the licences state.

| Source id | Library | Licence |
|---|---|---|
| `kicad-official`, `kicad-official-retired` | [KiCad Symbol Libraries](https://gitlab.com/kicad/libraries/kicad-symbols) | CC-BY-SA-4.0 with the KiCad Libraries Exception |
| `akl` | [Alternate KiCad Library](https://github.com/DawidCislo/Alternate-KiCad-Library) | CC-BY-SA-4.0 with the KiCad Libraries Exception |
| `sparkfun` | [SparkFun KiCad Libraries](https://github.com/sparkfun/SparkFun-KiCad-Libraries) | CC-BY-4.0 |
| `espressif` | [Espressif KiCad Libraries](https://github.com/espressif/kicad-libraries) | CC-BY-SA-4.0 with the KiCad Libraries Exception |
| `nordic` | [nordic-lib-kicad](https://github.com/hlord2000/nordic-lib-kicad) | CERN-OHL-P-2.0 |

The full licence texts are in the [`licenses`](https://github.com/TokitoAI/tokito-mcp/tree/main/licenses) directory of the repository and of the Docker image, and next to this file in a release: `CC-BY-SA-4.0.txt`, `CC-BY-4.0.txt`, `CERN-OHL-P-2.0.txt`, and the licence files of KiCad (`KiCad-Libraries-LICENSE.md`), the Alternate KiCad Library (`Alternate-KiCad-Library-LICENSE.md`) and Espressif (`Espressif-LICENSE.md`).

## The KiCad Libraries Exception

The sources marked "with the KiCad Libraries Exception" are licensed under [CC-BY-SA-4.0](https://creativecommons.org/licenses/by-sa/4.0/legalcode) with this exception:

> To the extent that the creation of electronic designs that use 'Licensed Material' can be considered to be 'Adapted Material', then the copyright holder waives article 3 of the license with respect to these designs and any generated files which use data provided as part of the 'Licensed Material'.

So a design made with these symbols carries no attribution or share-alike obligation. The exception does not cover redistribution of the libraries themselves, as a whole or in part. Our modified copies of these sources are therefore made available under the same licence, CC-BY-SA-4.0 with the same exception.

## KiCad Symbol Libraries

Copyright © The KiCad Developers and the KiCad library contributors. Licence text: [LICENSE.md](https://gitlab.com/kicad/libraries/kicad-symbols/-/blob/63659d9742145fe38f5a04081971d3ca3944c313/LICENSE.md); see also <https://www.kicad.org/libraries/license/>.

The catalog uses two commits of this library: a current one, and an older one that supplies only the symbols the current one no longer has. The KiCad footprints in the catalog come from [kicad-footprints](https://gitlab.com/kicad/libraries/kicad-footprints), under the same licence and exception, and are packed unmodified.

## Alternate KiCad Library

By Dawid Cisło, a derivative of the KiCad Library made by the KiCad community. Licence statement: [README.md](https://github.com/DawidCislo/Alternate-KiCad-Library/blob/cf93181d5934eca1b0560f66895f1b06958700f7/README.md).

Additional modification: a leading `<library>:` is removed from the symbol names that carry one, and an alternate drawing whose pin numbers or names contradict the normal drawing is left out.

## SparkFun KiCad Libraries

By SparkFun Electronics, licensed under [Creative Commons Attribution 4.0 International](https://creativecommons.org/licenses/by/4.0/). The licence is stated in the library's [README.md](https://github.com/sparkfun/SparkFun-KiCad-Libraries/blob/07c18b5615d41bbc062f542906ab9c5d959cd9ce/README.md). It requires attribution and has no share-alike condition. The KiCad Libraries Exception does not apply to SparkFun's own work.

SparkFun's repository includes symbols taken from the KiCad libraries. Those stay under KiCad's licence, CC-BY-SA-4.0 with the KiCad Libraries Exception. Symbols whose pins and graphics are identical to an official KiCad symbol are left out of this catalog. A symbol that SparkFun edited from a KiCad one can remain, and the KiCad part of it keeps KiCad's licence.

Additional modification: an alternate drawing whose pin numbers or names contradict the normal drawing is left out.

## Espressif KiCad Libraries

By Espressif Systems. Licence text: [LICENSE.md](https://github.com/espressif/kicad-libraries/blob/d5b68fd9269c639b3a60681e00b91df33b4db4a3/LICENSE.md).

## nordic-lib-kicad

By hlord2000. This is a community library. It is not published or endorsed by Nordic Semiconductor.

Licensed under the CERN Open Hardware Licence Version 2 - Permissive: [LICENSE](https://github.com/hlord2000/nordic-lib-kicad/blob/05a4dae2427fde6be0e190d6c9169eae1b3dae51/LICENSE), also at <https://spdx.org/licenses/CERN-OHL-P-2.0.html>. It is a permissive licence with no share-alike condition; notices, including this one, must be kept when the data is passed on. The KiCad Libraries Exception does not apply to it.

## Source code

The server source code in this repository is separately licensed; see [LICENSE](https://github.com/TokitoAI/tokito-mcp/blob/main/LICENSE).
