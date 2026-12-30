# Themes

The default theme, `terminal`, uses your terminal's own colors. The other
built-in themes map well-known open-source palettes onto cluster-cli's color
roles. All of them are distributed under the MIT license.

| Theme | Appearance | Palette source | License and copyright |
|-------|------------|----------------|-----------------------|
| `terminal` | follows the terminal | your terminal | - |
| `dracula` | dark | [dracula/dracula-theme](https://github.com/dracula/dracula-theme) | MIT, © Dracula Theme |
| `nord` | dark | [nordtheme/nord](https://github.com/nordtheme/nord) | MIT, © Sven Greb |
| `catppuccin-mocha` | dark | [catppuccin/palette](https://github.com/catppuccin/palette) | MIT, © Catppuccin |
| `catppuccin-latte` | light | [catppuccin/palette](https://github.com/catppuccin/palette) | MIT, © Catppuccin |
| `tokyo-night` | dark | [tokyo-night/tokyo-night-vscode-theme](https://github.com/enkia/tokyo-night-vscode-theme) | MIT, © Enkia |
| `gruvbox-dark` | dark | [morhetz/gruvbox](https://github.com/morhetz/gruvbox) | MIT/X11, © Pavel Pertsev |
| `gruvbox-light` | light | [morhetz/gruvbox](https://github.com/morhetz/gruvbox) | MIT/X11, © Pavel Pertsev |
| `solarized-dark` | dark | [altercation/solarized](https://github.com/altercation/solarized) | MIT, © Ethan Schoonover |
| `solarized-light` | light | [altercation/solarized](https://github.com/altercation/solarized) | MIT, © Ethan Schoonover |
| `one-dark` | dark | [atom/one-dark-syntax](https://github.com/atom/one-dark-syntax) | MIT, © GitHub Inc. |
| `rose-pine` | dark | [rose-pine/palette](https://github.com/rose-pine/palette) | MIT, © mvllow |
| `rose-pine-dawn` | light | [rose-pine/palette](https://github.com/rose-pine/palette) | MIT, © mvllow |

## Changes to the palettes

The mapping of palette colors to roles is cluster-cli's own, and some choices
differ from the originals so that every theme meets the contrast minimums
(4.5:1 for text, 3:1 for status colors, muted text and the selected row):

- Muted text does not always use the palette's comment color (`nord`), and
  `tokyo-night` lightens it.
- Solarized uses `base01`/`base0` for body text.
- `catppuccin-latte` darkens peach, yellow and green; `solarized-light`
  darkens yellow, cyan and green; `rose-pine-dawn` darkens rose and gold.

## MIT license

Each palette above is used under these terms, with the copyright holder named
in the table:

> Permission is hereby granted, free of charge, to any person obtaining a copy
> of this software and associated documentation files (the "Software"), to deal
> in the Software without restriction, including without limitation the rights
> to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
> copies of the Software, and to permit persons to whom the Software is
> furnished to do so, subject to the following conditions:
>
> The above copyright notice and this permission notice shall be included in
> all copies or substantial portions of the Software.
>
> THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
> IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
> FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
> AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
> LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
> OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
> SOFTWARE.
