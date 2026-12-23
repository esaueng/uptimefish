# Theming Uptime Fish

This guide is for people and AI agents changing how an Uptime Fish account
looks. The server serves it at `GET /api/v1/theme/guide`, so an agent with
an API token can read it from the server it is changing.

A theme pack is a small JSON document that sets the account's colours,
fonts, corner radius and scenery. It is laid over the Fish theme on every
signed-in page, and on status pages that opt in. It is data, never code:
every value is checked, so a pack cannot break pages, leak data or hide text.
People who would rather not write JSON can choose a theme under
**Settings → Appearance** in the dashboard, or make one from a brand colour
in the theme studio there, which saves the same pack. Seven built-in themes
come with the app: Deep Sea, Kelp, Coral, Sonar, Newsprint, Harbour (quiet
greys, no artwork) and Lighthouse (the highest contrast).

## What you need

- The server's address, such as `https://status.example.com`.
- An API token for an owner or admin, created under **API tokens** in the
  dashboard, without **read-only**. A read-only token may only make `GET`
  and `HEAD` requests: it can read this guide and the packs, but not
  validate or store one.

Send the token as `Authorization: Bearer <token>` on every request below,
and `Content-Type: application/json` with every body. Every path is under
`/api/v1`.

## The workflow

1. **Start from what is there.** `GET /theme` answers `{"theme": pack}`
   with the account's pack, or `{"theme": null}` when it has none.
   `GET /theme/fish` answers `{"theme": pack}` with the Fish theme's own
   colours as a valid pack: start from it rather than inventing every
   colour. The pack is the value of `theme`, not the whole answer.
2. **Edit.** Change what you want; leave out what should stay Fish.
3. **Check.** `POST /theme/validate` with the pack itself as the body. It
   stores nothing and answers `{"valid", "problems", "css"?}`. Each problem
   has a `path`, such as `dark.muted`, and a message that names the colours
   it compared and the contrast it reached. Fix every problem and check again.
4. **Store.** `PUT /theme` with the valid pack as the body. It takes
   effect on the next page load. **Settings → Appearance** shows it as one
   of the account's own themes; with the name of one that is there already,
   it counts as that theme's new version.
5. **Undo.** `DELETE /theme` goes back to the Fish theme. The
   dashboard's theme studio has the same reset. `PUT` and `DELETE` do not
   keep the theme they replace, so save what `GET /theme` answers first.

Status pages show the pack only when **Use the account's theme** is ticked
in the page's settings. Over the API, that is `use_theme: true`.
`PUT /status-pages/{id}` replaces the whole page, and refuses fields it does
not take, so build the body from `GET /status-pages/{id}`:

- keep `slug`, `title`, `description`, `published`, `custom_hostname`,
  `bar_window` and `subscriptions_enabled`;
- keep `sections`, but drop each section's `id`; each keeps its `name` and
  `monitors`;
- drop `id`, `monitors`, `subscriptions_available`, `created_at` and
  `updated_at`;
- set `use_theme` to `true`.

## The format

```json
{
  "schema": 1,
  "name": "Square and geometric",
  "fonts": { "body": "humanist", "headings": "geometric" },
  "radius": 0,
  "scenery": false
}
```

Only `schema` (always `1`) and `name` are required. The pack above keeps
the Fish colours, changes fonts and corners, and hides the artwork. Add
`dark`, `light` or both to change colours: a palette, when given, lists all
21 colours below as `#rrggbb`, so copy one from `GET /theme/fish` and edit
it. Leave out what should stay Fish. `GET /theme/schema` describes the
format as a JSON Schema.

| Colour | Paints |
|---|---|
| `bg` | The page behind everything |
| `surface`, `surface_2`, `surface_3` | Cards, raised areas inside cards, the current navigation entry |
| `border` | Quiet dividers, and empty uptime squares |
| `border_strong` | Field and control edges |
| `text`, `text_2`, `muted` | Body text, secondary text, hints and labels |
| `accent` | Links |
| `focus` | The keyboard focus ring |
| `primary`, `primary_text` | Primary buttons and their labels |
| `button` | Secondary buttons, labelled in `text` |
| `danger`, `danger_text` | Destructive buttons and their labels |
| `up`, `warn`, `down`, `paused`, `maint` | Status: up, degraded, down, paused, in maintenance |

Status colours are also text and badge labels, so they must read as text
on every background. Keep their meaning: `up` should look fine, `down`
alarming, and the five should be easy to tell apart.

Fonts are one of `system`, `slab`, `serif`, `book`, `rounded`, `humanist`,
`geometric` or `mono`. `slab` is Besley, the Fish theme's own heading face,
which the server hosts itself; the others are fonts people already have, so
nothing is ever fetched from another site. `radius` is the corner radius in
pixels, from 0 (square) to 16.

`scenery` says whether the sea artwork is shown. Leave it out, or set it to
`true`, to keep it; `false` hides it, for a plain page.

## From one brand colour

A whole pack can be made from a single colour, so nobody has to choose 42.
In the `uptimefish-core` crate this is
`ThemePack::from_brand(name, brand, mood)`. It works for any colour,
including black, white and neon, and the result always passes the checks
below. A generated pack is an ordinary pack: edit it like any other.

- **Primary buttons** are the brand colour itself, unless it would vanish
  into the page. A very dark brand is lightened on the dark page just enough
  to stand out, and a very pale one is darkened on the light page until a
  white label reads on it. The label is white where white reads, and dark
  where it does not.
- **Links** take the brand's hue at a lightness that reads.
- **Backgrounds** are deep and pale versions of the brand's hue. The mood
  says how strong: `calm` is nearly neutral, `tinted` (the default) is as
  clearly coloured as the Fish theme, and `bold` is stronger still. A grey
  brand gives grey pages in every mood.
- **Status colours** stay green, amber, red and violet, whatever the brand.
- Fonts, corners and scenery are left out, so they stay Fish.

## What is checked

Each palette must pass the same WCAG contrast checks as the built-in
looks. `POST /theme/validate` reports each failure with the exact ratio,
so you can adjust and check again rather than calculate.

- 4.5:1 for `text`, `text_2`, `muted`, `accent` and the five status
  colours on `bg` and each surface.
- 3:1 for `focus` and `border_strong` on `bg` and each surface.
- 4.5:1 for `primary_text` on `primary`, `danger_text` on `danger`,
  `text`, `text_2` and `muted` on `button`, and `bg` on `down`.
- 3:1 for `up`, `warn`, `down` and `maint` against `border`.
- Badges and notices sit on a 10% tint of a status colour over `bg`,
  `surface` and `surface_2`. On the tint of each of `up`, `warn`, `down`
  and `maint`, that colour itself, `text` and `accent` need 4.5:1.
- A dark palette's `bg` is darker than its `text`; a light one's is
  lighter.

When a colour fails, move it away from the background in lightness: darker
on a light palette, lighter on a dark one. Keep its hue so it still means
the same thing.

## Repair

A pack that fails the contrast checks can be repaired instead of adjusted
by hand. In the `uptimefish-core` crate this is `ThemePack::repaired()`,
which returns the repaired pack and a list of what changed, each with its
`path`, `from` and `to`. It follows the same advice:

- Colours that pass are not touched, and a pack that passes comes back as it
  was.
- A failing colour moves in lightness only, and no further than it must.
- A background moves only when nothing readable could be put on it, such as
  a pale card in a dark palette. Backgrounds that move together keep the
  steps between them.
- Only colours are repaired. A bad name, schema version or radius is still
  reported.

## The stylesheet

The server compiles the pack to a stylesheet of custom properties and links
it after `app.css`. Nothing in it is taken from the pack as text.

| Selector | Sets |
|---|---|
| `:root:root` | Fonts, corner radius and, for `scenery: false`, `--scene: none` |
| `:root:root:not([data-theme="light"])`, unless the system prefers light | The dark palette |
| `:root:root[data-theme="dark"]` and `.scheme-dark.scheme-dark` | The dark palette |
| `:root:root:not([data-theme="dark"])`, when the system prefers light | The light palette |
| `:root:root[data-theme="light"]` and `.scheme-light.scheme-light` | The light palette |

Names are doubled so that these rules outrank the ones in `app.css`. An
element with the class `scheme-dark` or `scheme-light` gets that scheme's
colours whatever the rest of the page shows, which is how a preview can show
both side by side. Give such an element its own `background: var(--bg)` and
`color: var(--text)`: inherited colours are the page's.

The stylesheet's address holds a hash of its text, so a changed pack, or a
new version that compiles packs differently, gets a new address.

## Without a server

The `uptimefish` binary works on pack files offline, with no config or
database:

```sh
uptimefish theme fish > acme.json    # the Fish colours to start from
uptimefish theme validate acme.json  # every problem, or "valid"
uptimefish theme css acme.json       # the stylesheet it compiles to
uptimefish theme schema              # the JSON Schema
```

`validate` and `css` exit with status 1 when the pack is not valid. Give
`-` as the file to read standard input.

## A prompt to give your agent

> Restyle my Uptime Fish dashboard. The server is `<address>` and the API
> token is in `$UPTIMEFISH_TOKEN`. Read `GET /api/v1/theme/guide` first and
> follow it. I want: `<describe the look, such as "our navy and orange
> brand, square corners, a geometric sans-serif">`. Keep it readable in
> both light and dark. Validate until there are no problems, store it, and
> tell me what you changed.
