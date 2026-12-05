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
| `bg-secondary` | canvas `#f6f7f2` | ink `#093344` | Page, sidebars, fields, quiet buttons |
| `bg-panel` | soft pill `#eceeee` | nav active `#0e4254` | Active row, quiet hover |
| `border` | hairline `#e5e6e6` | `#264b5a` | 1px lines |

**Accent colors**:

- `brand` - Primary action colour: ink in light, lime in dark. Text on it uses `text-on-brand` (white in light, ink in dark). Hover uses `brand-hover` (ink deep in light, lime deep in dark).
- `attention` - Lime `#e0ff82` in both themes, with `text-on-attention` (ink). Use it for work that needs an answer, highlights and the logo mark. Never use lime as text or as an icon on white.
- `error`, `success`, `warning`, `info` - Status text and icons. Status backgrounds use the same token at 10% (`bg-error/10`, `bg-warning/10`).
- `merged` - Merged state.

**Console colors**: `--console-background` and `--console-foreground` (white and ink in light, ink deep and `#dde6ea` in dark). The xterm terminal reads them in `../web-core/src/shared/lib/terminalTheme.ts` and follows the theme class on `<html>`.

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

`BrandLogo` (`@bettercoding/ui/components/BrandLogo`) shows the Patricia mark and the "Patricia Coding" wordmark. It takes its size from the font size, for example `<BrandLogo className="text-xl" />`. The head image is `packages/public/patricia-head.svg`.

### Example Component Styling

```tsx
// Input field
className="px-base bg-secondary rounded-lg border text-base text-normal placeholder:text-low focus:outline-none focus:ring"

// Button (icon)
className="flex items-center justify-center rounded-md text-low hover:text-normal hover:bg-panel"

// Popover
className="bg-primary border border-border rounded-xl p-base shadow-float"

// Sidebar container
className="w-64 bg-secondary shrink-0 p-base"
```

### Architecture Rules

- **View components** (in `views/`) should be stateless - receive all data via props
- **Container components** (in `containers/`) manage state and pass to views
- **UI components** (in `ui-new/`) are reusable primitives
- File names in `ui-new/` must be **PascalCase** (e.g., `Field.tsx`, `Label.tsx`)
