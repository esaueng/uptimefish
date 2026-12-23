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
| `app.css` | Hand-written styles: design tokens as CSS variables, dark and light themes, the scenery and its motion. Text is in the system's fonts, headings in Besley. |
| `favicon.svg` | The tab's mark: the woodcut mackerel's head on a navy tile, from the Uptime Fish logo pack. The wordmark itself is inline SVG (`templates/icons.html`), coloured by app.css. |
| `favicon-down.svg` | Shown while a monitor is down: the mackerel's bones on a red tile. |
| `theme-init.js` | A classic script that applies the `uf_theme` cookie before the first paint, for cached pages. |
| `js/app.js` | The dashboard's entry module; imports the modules below. |
| `js/theme.js` | Theme toggle and menu choice, saved in the `uf_theme` cookie, and the switch that keeps the scenery still (`uf_still`). |
| `fonts/besley-700.woff2` | The headings' font; see [Fonts](#fonts). |
| `js/fish.js` | Keeps the favicon's down badge current, and rests the monitor table's refresh and the scenery in a hidden tab. |
| `js/menus.js` | One open `<details>` menu at a time; Escape, outside clicks and tabbing on close it. |
| `js/time.js` | Shows `<time data-local>` in the browser's time zone and keeps `<time data-relative>` text such as "5 minutes ago" current. |
| `js/toasts.js` | Short messages in the corner: what the last form did, a form the server did not answer, or a monitor that went down while the dashboard was open. |
| `js/actions.js` | Copy buttons (`data-copy`), show-password buttons (`data-reveal`) and table rows that open where they are clicked (`data-row-link`). |
| `js/palette.js` | The Ctrl-K command palette dialog and its keyboard navigation. |
| `js/groups.js` | Collapsible monitor groups, remembered in the `uf_collapsed` cookie, and the monitor rows that open to show more. |
| `js/filters.js` | Keeps the open Filter menu, the focus and what is being typed when a filter replaces the monitor list. |
| `js/place.js` | Puts back the scroll, the open rows and the focus after an action that reloads the page it was made from, such as Pause. |
| `js/appearance.js` | Previews a theme from the gallery in Settings, Appearance on the page itself, by swapping its theme stylesheet. |
| `js/theme_editor.js` | The theme studio's live side: previews the draft as fields change, shows each contrast problem at its field, fills in the colours a brand colour makes and undoes that step by step, and asks before leaving unsaved changes. |
| `js/fields.js` | The monitor form: keeps what was typed when the kind of check changes, and fills in the usual lengths of time and the tags in use. |
| `js/quickfill.js` | Shortcuts on forms: a maintenance window's times in the reader's own zone, a length that fills in its end, words to start an incident update with, a filter over long lists of monitors and a status page's address from its title. |
| `js/kinds.js` | Keeps what was typed for each kind of notification channel while another is looked at. |
| `js/strips.js` | Keeps the current filter chip or settings tab in view where the strip scrolls sideways, on phones, and what the keyboard reaches fully in view. |
| `js/forms.js` | Moves focus to the first field marked invalid when a form comes back with errors, or to the question when it comes back asking for one. |
| `js/bulk.js` | Select-all, the selected count and the bulk action bar, kept across refreshes. |
| `js/chart.js` | Draws response-time charts with uPlot from `data-series` URLs, and changes their period in place. |
| `js/public.js` | The public status pages' entry module: theme toggle, times in the reader's zone, the squares by keyboard, and a refresh in place every minute while the page is open. |

Every script is a static file because the CSP allows no inline scripts.
Modules import each other by relative path, which resolves inside the same
hashed `/assets/{version}/` directory.

## Fonts

`fonts/besley-700.woff2` is Besley at weight 700, by the Besley Project
Authors, under the SIL Open Font License 1.1 (`fonts/besley-OFL.txt`). It is
cut from the variable font at
<https://github.com/google/fonts/tree/main/ofl/besley> with fonttools:
`fontTools.varLib.instancer` fixes the weight and `pyftsubset` keeps Latin-1,
Latin Extended-A and common punctuation, which is 20 KB. Other scripts fall
back to a system serif. Its SHA-256 is
`cb5bd35e7dac5e01743740176e414970b72c712f310f61f6987f9dde5a306753`.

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
