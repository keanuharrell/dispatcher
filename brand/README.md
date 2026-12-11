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

| Name | Hex | Use |
| --- | --- | --- |
| Enamel cobalt | `#1F3A93` | Brand, the mark, links, header |
| Enamel white | `#F5F6F1` | Light background, the mark on cobalt |
| Signal yellow | `#F2B705` | The lamp; the one accent. Never text on white. |
| Board slate | `#23272F` | Dark background, departure board |
| Flap ink | `#E9E4D4` | Text on slate |
| Rail grey | `#6B7280` | Muted text and rules |

## Rules

- The lamp hangs off the stem's top right. Never place it directly on the
  stem: it reads as "di".
- The lamp is always signal yellow, whatever colour the rest of the mark is.
- The website uses the mark followed by the "dispatche.rs" wordmark, whose
  period is also a signal-yellow lamp (`site/src/assets/logo.svg`).
