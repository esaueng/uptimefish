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
| `app.css` | Hand-written styles: design tokens as CSS variables, the Fish and Basic (`plain`) looks in dark and light themes, system fonts. |
| `favicon.svg`, `favicon-plain.svg` | The tab's mark: the woodcut mackerel's head on a navy tile, from the Uptime Fish logo pack, and the Basic look's pixel-art fish on a navy square, which Basic also shows in the top bar and on its status pages. The Fish wordmark itself is inline SVG (`templates/icons.html`), coloured by app.css. |
| `favicon-down.svg`, `favicon-plain-down.svg` | Shown while a monitor is down: the mackerel's bones on a red tile, and the pixel fish with a red badge. |
| `theme-init.js` | A classic script that applies the `uf_theme` and `uf_look` cookies before the first paint, for cached pages, and marks the page as one where scripts run (`data-scripts`). |
| `js/app.js` | The dashboard's entry module; imports the modules below. |
| `js/theme.js` | Theme toggle and menu choice, saved in the `uf_theme` cookie. |
| `js/look.js` | Look toggle and menu choice (fish or plain), saved in the `uf_look` cookie. |
| `js/fish.js` | The aquarium's extras: keeping the favicon's down badge current, resting the monitor table's refresh and pausing the rocking boat in a hidden tab. |
| `js/menus.js` | One open `<details>` menu at a time; Escape and outside clicks close it. |
| `js/time.js` | Shows `<time data-local>` in the browser's time zone and keeps `<time data-relative>` text such as "5 minutes ago" or "in 5 days" current. `data-local="short"` is "31 Jan 14:05" for lists, `data-until` a stretch of time, and `<time data-soon>` counts down, "in 40 seconds". |
| `js/toast.js` | Notices in the page's corner: what a button did, or what went wrong (`src/notice.rs`). |
| `js/actions.js` | Buttons that act and keep the page (`data-act`): check now, pause, resume. |
| `js/copy.js` | Copy buttons (`data-copy`). |
| `js/shortcuts.js` | Keyboard shortcuts (`data-key`), and the list of them that `?` opens. |
| `js/filters.js` | Keeps the Filter menu open between choices, and filters the short lists in Settings as you type (`data-list-filter`). |
| `js/settings.js` | The forms and lists under Settings, Status pages and Maintenance: choosing among many monitors (`data-chooser`), and a maintenance window's times in the reader's own zone. |
| `js/palette.js` | Quick search (Ctrl-K): the dialog, its keyboard navigation and choosing what it found. |
| `js/groups.js` | Collapsible monitor groups, remembered in the `uf_collapsed` cookie. |
| `js/theme_editor.js` | The theme editor's live preview: points the page's theme stylesheet at a preview of the draft as fields change. |
| `js/fields.js` | The monitor form: keeps what was typed when the kind of check changes, adds `https://`, suggests the name and sums up the closed settings. |
| `js/strips.js` | Keeps the current filter chip or settings tab in view where the strip scrolls sideways, on phones. |
| `js/forms.js` | Moves focus to the first field marked invalid when a form comes back with errors. |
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
