# Dispatcher brand

The mark is the "Signal d": a lowercase d whose stem carries a signal lamp.
These are the final files; don't redraw them, export from them.

| File | What it is |
| --- | --- |
| `logo-mark.svg` | The mark in enamel cobalt, for light backgrounds. |
| `logo-mark-white.svg` | The mark in enamel white, for cobalt or dark backgrounds. |
| `logo-mark-16.svg` | The mark redrawn for 16 px (thicker strokes, bigger lamp). |
| `favicon.svg` | Browser icon: the white mark on a rounded cobalt square. |
| `favicon-16.svg` | The same, drawn for 16 px. |
| `favicon.ico` | Fallback browser icon (16 and 32 px). |
| `apple-touch-icon.png` | 180 px icon for iOS home screens. |
| `icon-192.png`, `icon-512.png` | Web app manifest icons. |
| `app-icon.svg` | Desktop app icon source (1024 px canvas with the macOS margin). |
| `AppIcon.icns` | macOS app icon, built from `app-icon.svg`. |

## Palette

The site is dark first. Signal yellow is the only accent and stays small: the
lamp, status dots, focus rings, active markers. Never a large fill, never text
on white.

| Name | Hex | Use |
| --- | --- | --- |
| Page | `#0A0B0D` | Dark background |
| Panel | `#121317` | Raised panels, code |
| Hairline | `#23252B` | 1px borders and dividers |
| Text | `#EDEEF0` | Text on dark |
| Muted | `#8B909A` | Secondary text (6.1:1 on page) |
| Signal yellow | `#F2B705` | The lamp; the one accent |
| Enamel cobalt | `#1F3A93` | The mark on light backgrounds; the screenshot gradient |
| Violet | `#4B2A8C` | The screenshot gradient only |
| Enamel white | `#F5F6F1` | The mark on dark backgrounds |

Type: Geist for everything, Geist Mono for code, API names and annotations.

## Rules

- The lamp hangs off the stem's top right. Never place it directly on the
  stem: it reads as "di".
- The lamp is always signal yellow, whatever colour the rest of the mark is.
- On dark backgrounds use `logo-mark-white.svg`; on light, `logo-mark.svg`.
- The website sets the wordmark "dispatche.rs" next to the mark as live text in
  Geist Medium, with the period in signal yellow
  (`site/src/components/Logo.astro`).
