## New Design System Styling Guidelines

### CSS Variables & Tailwind Config

The new design follows the Patricia Design System. The tokens live in `../web-core/src/app/styles/new/index.css` (light values in `:root`, dark values in `.dark`). `tailwind.new.config.js` maps them to Tailwind utilities.

Use the semantic tokens in components. Do not use Tailwind palette colours (`gray-*`, `blue-*`, `amber-*`, `black`, `white`), hex or rgb values, or arbitrary shadows. These keep their own colours:

- Syntax highlighting and diff colours
- The ANSI classes and the terminal ANSI palette
- Third-party logos (agents, IDEs, OAuth providers)
- User-chosen data colours, such as tag colours
- User or agent HTML content

Do not add `dark:` variants for colour or shape. Each token carries its light and dark value.

### Colors

**Text colors**:

| Token | Light | Dark | Use |
|---|---|---|---|
| `text-high` | ink deep `#041b25` | white | Headings, primary text |
| `text-normal` | ink `#093344` | `#dde6ea` | Standard text, links |
| `text-low` | body `#5a6d77` | `#aec0c8` | Secondary text, placeholders |

**Background colors**:

| Token | Light | Dark | Use |
|---|---|---|---|
| `bg-primary` | white | ink deep `#041b25` | Panels, dialogs, popovers, menus |
| `bg-secondary` | canvas `#f6f7f2` | ink `#093344` | Page, sidebars, quiet buttons |
| `bg-panel` | soft pill `#eceeee` | nav active `#0e4254` | Active row, quiet hover |
| `bg-input` | paper 2 `#f7f8f8` | ink `#093344` | Fields |
| `bg-window` | ink `#093344` | ink deep `#041b25` | The app window behind the chrome and the page panel |
| `border` | hairline `#e5e6e6` | `#264b5a` | 1px lines |

**Accent colors**:

- `brand` - Primary action colour: ink in light, lime in dark. Text on it uses `text-on-brand` (white in light, ink in dark). Hover uses `brand-hover` (ink deep in light, lime deep in dark).
- `attention` - Lime `#e0ff82` in both themes, with `text-on-attention` (ink). Use it for work that needs an answer, highlights and the logo mark. Never use lime as text or as an icon on white.
- `error`, `success`, `warning`, `info` - Status text and icons. Status backgrounds use the same token at 10% (`bg-error/10`, `bg-warning/10`).
- `merged` - Merged state.

**Console colors**: `--console-background` and `--console-foreground` (white and ink in light, ink and `#dde6ea` in dark). They match the fill of the page panel. The xterm terminal reads them in `../web-core/src/shared/lib/terminalTheme.ts` and follows the theme class on `<html>`.

### Typography

**Font families**:
- `font-app-sans` - Onest. Default UI text and labels, in sentence case.
- `font-app-heading` - Bricolage Grotesque. `h1`, `h2` and the wordmark.
- `font-app-mono` - IBM Plex Mono. Code, paths, hashes and keyboard keys only.

**Font sizes** (at the default 16px root size):
- `text-xs` - 12px
- `text-sm` - 14px
- `text-base` - 16px (default)
- `text-lg` - 18px
- `text-xl` - 20px

### Spacing

Custom spacing tokens:
- `p-half` / `m-half` - 4px
- `p-base` / `m-base` - 8px
- `p-plusfifty` / `m-plusfifty` - 12px
- `p-double` / `m-double` - 16px

### Border Radius

- `rounded-sm` / `rounded` - 8px. Tags, console buttons, menu rows.
- `rounded-md` - 10px. Small buttons and icon tiles.
- `rounded-lg` - 12px. Buttons and fields at normal size.
- `rounded-xl` - 16px. Cards, popovers, menus, toasts.
- `rounded-window` - 20px (`--radius-window`). The page panel of the app shell.
- `rounded-2xl` - 24px. Dialogs.
- `rounded-full` - Chips and status dots only.

### Shadow

There is one shadow, `shadow-float`. Every `shadow-*` size resolves to it. Use it only on floating surfaces: popovers, menus, dialogs, toasts and dragged items. Cards and in-flow controls have no shadow.

### Buttons

| Kind | Classes |
|---|---|
| Primary | `bg-brand text-on-brand hover:bg-brand-hover` |
| Secondary | `bg-primary border border-border text-normal hover:bg-secondary` |
| Quiet | `bg-secondary text-normal hover:bg-panel` |

- Focus: `focus-visible:outline-none focus-visible:ring`
- Disabled: `disabled:opacity-40`
- `PrimaryButton` variants `default`, `secondary` and `tertiary` are Primary, Secondary and Quiet.
- `Button` variants `default`, `outline` and `secondary` are Primary, Secondary and Quiet.

### Focus States

The `ring` utility draws a 3px ring at full opacity in the `ring` colour: ink (`#093344`) in light mode and lime deep (`#c7ea5a`) in dark mode. Rings are inset by default.

### Logo

`BrandLogo` (`@bettercoding/ui/components/BrandLogo`) shows the Patricia mark and the "Patricia Coding" wordmark. It takes its size from the font size, for example `<BrandLogo className="text-xl" />`. The head image is `packages/public/patricia-head.svg`. Inside `.surface-ink` the wordmark is white and the lime chip keeps the ink head, through the scoped tokens.

### App Shell

The shell follows Figma F11 "Console shell". The window is ink. The navbar and the workspaces sidebar sit on it with no line. The page is one rounded panel that floats on the ink.

- **Window**: the desktop roots of `SharedAppLayout` (local-web) and `RemoteAppShell` (remote-web) use `bg-window`. Both apps use the same shell.
- **Ink chrome**: the navbar (`Navbar.tsx`, desktop and phone top bar), the workspaces sidebar (`WorkspacesSidebar.tsx`), the left resize handle and the remote-web host rail carry the `.surface-ink` class. The class paints the window ink, sets the text colour and re-points the tokens below. Children keep using the normal utilities (`text-high`, `bg-panel`, `bg-brand`, `border`, `ring`) and get the on-ink colours.
- **Page panel**: the `.surface-panel` class gives `bg-primary`, `rounded-window` and `overflow-hidden`. `WorkspacesLayout` wraps everything right of the left sidebar (centre content and right sidebar) in it, with an 8px ink gutter (`PANEL_GUTTER`) on the top, right and bottom, and on the left when the sidebar is hidden. The gutter counts in the minimum content width, so the panel never clips the right sidebar. `NotificationsPage` uses the same panel and gutter. The collapsed-sidebar reopen tab sits on the gutter, so it takes `.surface-ink`. In remote-web, pages other than the workspaces and notifications keep a plain `bg-primary` surface.
- **Portals**: popovers, menus, tooltips and dialogs portal to `<body>`, so they keep the normal tokens. A floating surface that renders inside the chrome must portal too.
- **Phones** (below 768px): there is no panel and no gutter. The top bar and the Workspaces tab use `.surface-ink`. The bottom tab bar keeps the normal tokens. The `theme-color` is ink in light and ink deep in dark, to match the top bar.

**Ink palette**: `:root` defines each on-ink value once (`--ink`, `--ink-deep`, `--ink-nav`, `--ink-hairline`, `--ink-deep-hairline`, `--ink-field`, `--nav-active`, `--lime`, `--lime-deep` and the `--on-ink-*` text and status values). The dark theme and `.surface-ink` both read them.

`.surface-ink` sets exactly these tokens, and `color-scheme: dark`:

| Token in `.surface-ink` | Light | Dark |
|---|---|---|
| `bg-primary`, `bg-secondary` | ink `#093344` | ink deep `#041b25` |
| `bg-panel`, `muted`, `accent` | nav `#0e4254` | nav `#0e4254` |
| `text-high`, `accent-foreground` | white | white |
| `text-normal` | `#dde6ea` | `#dde6ea` |
| `text-low`, `muted-foreground` | `#aec0c8` | `#aec0c8` |
| `border` | white 12% on ink `#264b5a` | white 12% on ink deep `#22363f` |
| `input` | field `#215162`, 1.54:1 on ink | field `#215162`, 2.03:1 on ink deep |
| `brand`, `attention` | lime `#e0ff82` | lime `#e0ff82` |
| `brand-hover`, `brand-secondary`, `ring` | lime deep `#c7ea5a` | lime deep `#c7ea5a` |
| `text-on-brand`, `text-on-attention`, `destructive-foreground` | ink `#093344` | ink `#093344` |
| `destructive`, `error` | `#f4ab9a` | `#f4ab9a` |
| `success`, `warning`, `info`, `merged` | `#6fcf97`, `#f0b05a`, `#90c1ef`, `#94c4d1` | the same values |

Ink text on `brand-secondary` (the notification badge) is 9.78:1. Field text is white (8.68:1) and the placeholder is `#aec0c8` (4.62:1).

**Active nav row**: the `.nav-active` class paints the `--nav-active` fill `#2c6a7e`: 2.21:1 on ink and 2.92:1 on ink deep. Use it inside `.surface-ink` for the active `WorkspaceSummary` row, its action strip and the active navbar icons. Content on the fill is white (6.05:1), `#dde6ea` for `text-low` (4.78:1) or lime (5.42:1). The status tokens are white on the fill, and a merged PR shows the merge icon.

**Dark page panel**: in dark mode `.surface-panel` lifts its surfaces one step, so it reads above the ink-deep window. Each step is a distinct fill, so quiet hovers (`bg-secondary hover:bg-panel`) and selected rows show.

| Token in `.surface-panel` (dark only) | Value |
|---|---|
| `bg-primary` | ink `#093344` |
| `bg-secondary`, `input` | nav `#0e4254` |
| `bg-panel` | field `#215162`, 1.26:1 on nav |

| Text | On ink | On nav | On field |
|---|---|---|---|
| `text-high` (white) | 13.39 | 10.90 | 8.68 |
| `text-normal` `#dde6ea` | 10.57 | 8.61 | 6.86 |
| `text-low` `#aec0c8` | 7.12 | 5.80 | 4.62 |
| `error` `#f4ab9a` | 7.10 | 5.78 | 4.61 |
| `success` `#6fcf97` | 7.04 | 5.74 | 4.57 |
| `warning` `#f0b05a` | 7.05 | 5.74 | 4.58 |
| `info` `#90c1ef` | 7.05 | 5.74 | 4.57 |
| `merged` `#94c4d1` | 7.06 | 5.75 | 4.58 |

The border `#264b5a` is lighter than ink (1.43:1) and nav (1.16:1), and a little darker than the field (1.08:1).

### Example Component Styling

```tsx
// Input field
className="px-base bg-input rounded-lg border text-base text-normal placeholder:text-low focus:outline-none focus:ring"

// Button (icon)
className="flex items-center justify-center rounded-md text-low hover:text-normal hover:bg-panel"

// Popover
className="bg-primary border border-border rounded-xl p-base shadow-float"

// Sidebar container on the window ink
className="surface-ink w-64 shrink-0 p-base"
```

### Architecture Rules

- **View components** (in `views/`) should be stateless - receive all data via props
- **Container components** (in `containers/`) manage state and pass to views
- **UI components** (in `ui-new/`) are reusable primitives
- File names in `ui-new/` must be **PascalCase** (e.g., `Field.tsx`, `Label.tsx`)
