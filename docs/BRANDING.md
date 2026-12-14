# Cleanroom branding

A short guide to the Cleanroom logo, colours and type. The aim is a calm, trustworthy look: a clean room for your
photos, with a small spark for the moment everything is in order.

## Logo

| File | Use |
|---|---|
| [`assets/logo.svg`](assets/logo.svg) | Horizontal logo (mark + wordmark). README header, website, release notes. Adapts its wordmark to dark mode automatically. |
| [`assets/logo-mark.svg`](assets/logo-mark.svg) | Square mark on its own. App icon, avatars, social previews, small spaces. |
| [`assets/favicon.svg`](assets/favicon.svg) | Simplified mark tuned for 16–32 px (single sparkle, thicker shapes). |

**Concept.** A rounded teal tile (the room) holds a clean photo frame with a horizon. An amber four-point
sparkle sits where the sun would be, with a smaller one escaping the frame: the library is tidy.

**Wordmark.** "cleanroom", lowercase, bold system sans-serif, with "clean" in Ink and "room" in Teal
(Paper and Teal Light on dark backgrounds).

### Clear space and size

- Keep a margin around the logo at least equal to **one quarter of the mark's height** (16 px for a 64 px mark).
- Minimum size: mark 24 px (use `favicon.svg` below that), horizontal logo 120 px wide.

### Do

- Use the provided SVG files as they are.
- Place the mark on Paper, white, Ink or Night backgrounds; the teal tile carries its own contrast.
- Scale proportionally.

### Don't

- Recolour the tile, the frame or the sparkles, or add gradients, outlines or shadows to the files.
- Stretch, rotate or crop the mark, or separate the sparkle from the frame.
- Put the mark on busy photos or on mid-tone teal/green backgrounds where the tile disappears.
- Rewrite the wordmark in another typeface, in capitals ("CLEANROOM") or as two words ("Clean Room").
  In running text, write **Cleanroom**.

## Colours

The brand uses two colours plus neutrals.

| Name | Hex | Use |
|---|---|---|
| **Teal** | `#0D6E63` | Primary. Logo tile, links and buttons on light backgrounds, "room" in the wordmark. White text on Teal passes WCAG AA. |
| **Teal Light** | `#4FD1BD` | Teal for dark backgrounds: links, buttons (with Night text), "room" in the wordmark. |
| **Glint** | `#F4B740` | Accent. The sparkles, focus rings, small highlights. Never for body text; use dark text (`#2B1F00`) on it. |
| Ink | `#13201E` | Text on light backgrounds, code blocks. |
| Slate | `#4F625D` | Secondary text on light backgrounds. |
| Mist | `#DCE5E2` | Borders and dividers on light backgrounds. |
| Paper | `#F6F8F7` | Page background (light), photo frame in the mark. |
| Night | `#0E1715` | Page background (dark). |

Keep Glint rare: one or two touches per screen. Teal and Teal Light are never used together on the same background.

## Typography

No web fonts are loaded: Cleanroom uses the platform's system font, which is fast, private and familiar.

- **Text and headings**: `-apple-system, BlinkMacSystemFont, "Segoe UI Variable Text", "Segoe UI", Inter, Roboto,
  "Helvetica Neue", Arial, sans-serif`. Headings bold (700) with slightly tight letter-spacing (−0.02 em).
- **Code, paths and commands**: `ui-monospace, "SF Mono", "Cascadia Code", "JetBrains Mono", Menlo, Consolas,
  "Liberation Mono", monospace`.

## Voice

Plain, precise and reassuring. Say what Cleanroom does to the user's files, and what it never does. Avoid hype,
exclamation marks and claims the code does not back up. Everything public is written in English.
