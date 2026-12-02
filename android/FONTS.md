Fonts in `res/font/` (both SIL OFL 1.1, see `web-static/fonts/OFL.txt`) match the dashboard's typography:

- `inter.ttf`: Inter variable (latin), converted from `web-static/fonts/inter-latin-wght-normal.woff2`
  to TTF (`fontTools`: `TTFont(src); f.flavor = None; f.save(dst)`).
- `mono.ttf`: the dashboard's JetBrains Mono subset (`web-static/fonts/term-mono-Regular.woff2`),
  converted to TTF for `U+0000-024F,U+2000-206F` (`python -m fontTools.subset … --flavor= --unicodes=…`).
