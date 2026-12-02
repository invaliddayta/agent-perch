Fonts in `res/font/` (both SIL OFL 1.1, see `web/src/fonts/OFL.txt` and the Inter license in
`web/node_modules/@fontsource-variable/inter/LICENSE`), the dashboard's own, so the native screens
match it:

- `inter.ttf`: Inter variable (latin), from `@fontsource-variable/inter` `inter-latin-wght-normal.woff2`
  converted to TTF (`fontTools`: `TTFont(src); f.flavor = None; f.save(dst)`).
- `mono.ttf`: the dashboard's JetBrains Mono cut (`web/src/fonts/term-mono-Regular.woff2`), subset to
  `U+0000-024F,U+2000-206F` as TTF (`python -m fontTools.subset … --flavor= --unicodes=…`).
