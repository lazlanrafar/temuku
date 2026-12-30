# Design of the web app

How the components are layered and which tokens they use. Change this file in the same commit as a token, a shared atom or a layer.

## Layers

| Folder | Holds | May import |
|---|---|---|
| `src/components/atoms` | One element without knowledge of Temuku: button, input, textarea, native-select, icon, badge, bar, ring, dot, status-mark | no component |
| `src/components/molecules` | A small control for one task: menu, modal, form, card, chart, copy-line, range-picker, `select-{entity}` | atoms, molecules |
| `src/components/organisms/{module}` | A section of one feature. The name starts with the module: `server/server-card` | atoms, molecules, organisms |
| `src/components/layouts` | Frames of a page: `app-shell` with `app-sidebar`, `project-shell`, `auth-layout` | atoms, molecules, layouts |
| `src/views/{module}` | A whole page of a route, loaded when first opened: `server/server-list-view` | everything above |

`src/layers.test.ts` checks the imports and the names. `App.svelte` picks the view and hands the organisms of the top bar to the shell.

Files are in kebab-case, components in PascalCase: `import ServerCard from '../server/server-card.svelte'`.

Modules: agent, alert, auth, domain, hub, project, server, service, storage, user.

## Rules

- A component owns its look. A caller passes data, a `variant` or `size`, and classes that only place it (`mt-4`, `w-full`, `flex-1`).
- A missing look becomes a variant of the atom, never a class at the caller.
- Write `<Button>`, `<Input>`, `<Textarea>` and `<NativeSelect>`, not the elements with `.btn` or `.input`. One exception: the field of `service-reference-input`, which grows with its text and holds a button.
- Every search or filter field is the `search-input` molecule, which brings the search icon.
- What a page shows (range, tab, filter of a list) lives in the address. The filter inside an open menu does not.
- The search in the top bar (Cmd+K or Ctrl+K) leads to every place. A new page joins the list in `src/search.ts`.
- Settings with a few short sections scroll as one page (`settings-sections`). The settings of a project, a server, the hub and the own account show one section at a time (`settings-tabs`), with the section in the address. On wide screens a second side bar beside the first, below the top bar, picks it (`settings-nav`, passed to the shell as `second`); on small screens it is a line that scrolls above the section.
- A setting shows its value, a switch or a button, not an empty field: `setting-block` gives title and note, `reveal-field` opens a field only when asked for or filled and then keeps it open, also while it is emptied for another value, `list-field` shows one row per item and opens a field to add one. Forms that make something new keep their fields.
- A domain shows what the deployer last saw with `domain-status` (waiting, issuing, ready, not checked yet) and, until it works, a button to its DNS records (`domain/domain-records`). The settings of a service show it under each domain; the Domains sections of the hub and a project list them all (`domain/domain-table`).
- `service-state` says how a service is, on its card, in the list and in the panel. A failing one says since when and why. A failed second copy of a backup is a warning, never a failure: the first copy is good.
- A service shows the logo of what it runs (`service-logo`): found by words of its image name in `src/logos.ts` (Simple Icons, CC0), Docker for any other image. Logos load with the views that show them, never with the first load.
- What cannot be undone is said in a `.caution` box before its button.
- Every chart is the `plot` molecule (through `chart` or directly). It shows one tooltip beside the point under the pointer, a tap or the arrow keys (the chart is a slider: Home, End, Escape), with the time and each line with its swatch, and the limit when there is one. It flips at the edges and never covers the point. Synced charts move their point but show no tooltip. A value between two gaps, which no line reaches, is a dot.
- The first load stays under 80 kB of JavaScript (gzip). Views, dialogs and charts load when they open.

## Atoms with variants

| Atom | `variant` | `size` |
|---|---|---|
| Button, a link when it has `href` | `outline` (default), `primary`, `danger` (solid red, for what cannot be undone), `accent`, `ghost` (no border, next to an `accent` one), `joined` (the end of a `copy-line`), `icon`, `field` (opens something, looks and focuses like a field) | `md`, `sm` |
| Input | `text` (default), `code`, `search`, `joined` (the text of a `copy-line`, looks disabled) | `md`, `sm` (as high as a button) |
| Textarea | `text` (default), `code`, `prose` | |
| Ring | | `md`, `lg` |

A button whose `onclick` returns a promise shows a ring over its text until the promise ends, and takes no further click. A form does the same with its button. Pass `pending` only when the work starts elsewhere.

The menu molecule has `icon` (default), `more`, `row` and `crumb`. In a `row` the content of the button brings its own padding. A `crumb` is text in the breadcrumb of the top bar that shows a background on hover and keeps its place: on the canvas the server and the project switch that way.

## Tokens

Defined in `src/app.css`, for light and dark. Use the Tailwind names, never a colour value.

| Name | Use |
|---|---|
| `bg`, `card`, `tile`, `sidebar` | Page, card, quiet area in a card, side bar |
| `muted`, `muted-ink` | Hover and chosen rows, second text |
| `ink`, `line`, `field`, `ring` | Text, borders, borders of fields and buttons, the border of a field with focus |
| `primary`, `on-primary` | The main button and its text |
| `ok`, `warn`, `bad` | State. Never without a word or another shape |
| `s2`, `s3`, `s4` | Further lines in a chart |
| `--c-scroll` | The thumb of every scroll bar, thin, set once in `app.css` |
| `--c-canvas` | The dotted ground of the project canvas and its preview on project cards, a step off the cards |

- Text has a contrast of at least 4.5 to 1.
- Type: Geist, and Geist Mono for code, images and log lines. Body and buttons 14 px, small text 13 px, as in Vercel's dashboard. Numbers are tabular everywhere.
- Radius: 10 px for a card, 8 px for buttons, menus and fields, 6 px for rows.
- Colours and sizes follow the neutral theme of shadcn/ui; the dark colours and the text sizes follow Vercel's dashboard. On large screens a button is 32 px high with 14 px text, a small one (in a row) 28 px with 11 px text, a field 36 px with 14 px text and no fill. A field shows its focus with the `ring` colour on its border.
- Touch targets are 40 px high on small screens. The focus of a field changes only the colour of its border.
