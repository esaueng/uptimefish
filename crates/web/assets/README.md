# assets

Front-end files served from inside the binary: htmx for interactivity and
uPlot for charts, plus our own stylesheet and small scripts.
There is no npm, Vite or other front-end build step.

`src/assets.rs` embeds every file with `include_bytes!` and serves it at
`/assets/{version}/{name}`, where `version` is a hash of all of them, with
`Cache-Control: public, max-age=31536000, immutable` and an `ETag`.

## Our files

| File | Purpose |
| --- | --- |
| `app.css` | Hand-written styles: design tokens as CSS variables, the fish and plain looks in dark and light themes, system fonts. |
| `favicon.svg`, `favicon-plain.svg` | The tab's mark: the doodle fish on a paper badge, and its monochrome silhouette, which the plain look also shows in the top bar. The fish look draws the doodle inline (`icons.html`), coloured by app.css. |
| `fonts/kalam-bold.woff2` | Kalam Bold (SIL Open Font License 1.1, `fonts/OFL.txt`), subset to the letters of the "Uptime Fish" wordmark, the only handwriting in the fish look. |
| `favicon-down.svg`, `favicon-plain-down.svg` | The same with a red badge, shown while a monitor is down. |
| `aquarium-fish.svg` | The aquarium's swimming fish, animated by its own styles; `#worried`, `#maintenance`, `#still` and `#still-worried` pick its moods. app.css places it (`.fish-aquarium`). |
| `theme-init.js` | A classic script that applies the `uf_theme` and `uf_look` cookies before the first paint, for cached pages. |
| `js/app.js` | The dashboard's entry module; imports the modules below. |
| `js/theme.js` | Theme toggle and menu choice, saved in the `uf_theme` cookie. |
| `js/look.js` | Look toggle and menu choice (fish or plain), saved in the `uf_look` cookie. |
| `js/fish.js` | The aquarium's extras: the favicon's down badge as data refreshes, pausing in a hidden tab, recovery bubbles and "Feed the fish". |
| `js/menus.js` | One open `<details>` menu at a time; Escape and outside clicks close it. |
| `js/time.js` | Keeps `<time data-relative>` text such as "5 minutes ago" current. |
| `js/palette.js` | The Ctrl-K command palette dialog and its keyboard navigation. |
| `js/groups.js` | Collapsible monitor groups, remembered in the `uf_collapsed` cookie. |
| `js/bulk.js` | Select-all, the selected count and the bulk action bar, kept across refreshes. |
| `js/chart.js` | Draws response-time charts with uPlot from `data-series` URLs. |
| `js/public.js` | The public status pages' entry module: theme toggle and relative times. |

Every script is a static file because the CSP allows no inline scripts.
Modules import each other by relative path, which resolves inside the same
hashed `/assets/{version}/` directory.

## Vendored files

Each file is an unmodified copy of a pinned upstream release. The SHA-256
values are checked against the embedded bytes by a unit test in
`src/assets.rs`; update both when upgrading.

| File | Version | Source | SHA-256 | Licence |
| --- | --- | --- | --- | --- |
| `vendor/htmx-2.0.11/htmx.min.js` | htmx 2.0.11 | <https://github.com/bigskysoftware/htmx/releases/download/v2.0.11/htmx.min.js> (also `dist/htmx.min.js` in the npm package `htmx.org@2.0.11`) | `d6fdc75f204e6bdefa99b69bf1e6d4ac69b8a364f77929f45c13476b4000f717` | 0BSD, `vendor/htmx-2.0.11/LICENSE` |
| `vendor/uplot-1.6.32/uPlot.iife.min.js` | uPlot 1.6.32 | <https://raw.githubusercontent.com/leeoniya/uPlot/1.6.32/dist/uPlot.iife.min.js> (also in the npm package `uplot@1.6.32`) | `19c8d4c6ad88929a79f4ae49d6f7161566dfd0ba3d15cc495e974f787eb78f1f` | MIT, `vendor/uplot-1.6.32/LICENSE` |
| `vendor/uplot-1.6.32/uPlot.min.css` | uPlot 1.6.32 | <https://raw.githubusercontent.com/leeoniya/uPlot/1.6.32/dist/uPlot.min.css> (also in the npm package `uplot@1.6.32`) | `df630c6a8d6f8eeaff264b50f73ce5b114f646ffd9a0bb74f049b0a00135fa04` | MIT, `vendor/uplot-1.6.32/LICENSE` |

The licence files are the ones in the same npm packages (SHA-256
`d3d2456f76414f2456104660ebd65aff1c04cd7966b942bdabd63f3cdb316a38` for htmx,
`8f989229699b4fe2f1a0432d0e9edc338a8a911e250e2d1b01ecd770a5f5b1bd` for uPlot).

### Bundled font

`fonts/kalam-bold.woff2` is Kalam Bold 2.001 by the Indian Type Foundry,
under the SIL Open Font License 1.1 (`fonts/OFL.txt`, SHA-256
`f62ef357d3a1c3d27edd35a6e1ba350e8a8d13499797964eeadefbf0b3b15d1f`, from
<https://raw.githubusercontent.com/google/fonts/main/ofl/kalam/OFL.txt>).
Unlike the files above it is not an unmodified copy: it is a subset of
<https://raw.githubusercontent.com/google/fonts/main/ofl/kalam/Kalam-Bold.ttf>
(SHA-256 `2f6576601db015d4f6c08678120277fc8510b98c06e932ce7a6a9cbff4cbdded`)
to the letters of the wordmark, made with fontTools:

```sh
pyftsubset Kalam-Bold.ttf --text="Uptime Fish" --flavor=woff2   --layout-features=kern,liga,calt --no-hinting --desubroutinize   --output-file=kalam-bold.woff2
```

The font declares no Reserved Font Name, so the subset keeps it; app.css
names it "Uptime Fish Hand" anyway. Add letters to `--text` if the
wordmark changes.

### How the files were verified

Downloads are treated as untrusted until they match the published release
through two independent channels:

1. The npm tarballs `htmx.org-2.0.11.tgz` and `uplot-1.6.32.tgz` were
   checked against the `dist.integrity` SHA-512 that the npm registry
   publishes for those versions.
2. The files extracted from them were compared byte for byte with the copies
   at the GitHub release (htmx) and the git tag (uPlot) listed above. Both
   matched.

### Content Security Policy

Both libraries run under `script-src 'self'; style-src 'self'` without
changes. uPlot sets styles through the CSSOM, which the policy allows, and
needs `uPlot.min.css` loaded as a stylesheet. htmx would insert a `<style>`
element for its loading indicators, so the `htmx-config` meta tag in
`templates/base.html` turns that off (`includeIndicatorStyles: false`), as
well as `eval`-based features (`allowEval: false`).
