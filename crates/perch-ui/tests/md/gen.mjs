// Expected HTML for the Markdown parity test (src/md.rs): renders every `md` in fixture.json
// with the TS baseline's renderer (marked 16.4.2 + web/src/md.ts, copied below) and writes the
// `html` back. To add a case, append `{"md": "..."}` to fixture.json, then run:
//   node crates/perch-ui/tests/md/gen.mjs <path to marked's lib/marked.esm.js>
import { readFileSync, writeFileSync } from "node:fs";
const { Marked } = await import(process.argv[2]);
const dir = new URL(".", import.meta.url).pathname;

// ---- web/src/md.ts (TS baseline), verbatim apart from the export
const esc = (s) => s.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);
const safe = (href) => (/^(https?:|mailto:|#|\/)/i.test(href) ? href : "#");
const marked = new Marked({
	gfm: true,
	breaks: true,
	renderer: {
		html({ text }) {
			return esc(text);
		},
		link({ href, title, tokens }) {
			const inner = this.parser.parseInline(tokens);
			return `<a href="${esc(safe(href))}"${title ? ` title="${esc(title)}"` : ""} target="_blank" rel="noopener noreferrer">${inner}</a>`;
		},
		image({ href, text }) {
			return `<a href="${esc(safe(href))}" target="_blank" rel="noopener noreferrer">${esc(text || href)}</a>`;
		},
		table(token) {
			const head = token.header.map((c) => `<th${c.align ? ` style="text-align:${c.align}"` : ""}>${this.parser.parseInline(c.tokens)}</th>`).join("");
			const rows = token.rows
				.map((r) => `<tr>${r.map((c) => `<td${c.align ? ` style="text-align:${c.align}"` : ""}>${this.parser.parseInline(c.tokens)}</td>`).join("")}</tr>`)
				.join("");
			return `<div class="tbl"><table><thead><tr>${head}</tr></thead><tbody>${rows}</tbody></table></div>`;
		},
	},
});
// ----

const corpus = JSON.parse(readFileSync(dir + "fixture.json", "utf8")).map((c) => c.md);
const out = corpus.map((md) => ({ md, html: marked.parse(md, { async: false }) }));
writeFileSync(dir + "fixture.json", JSON.stringify(out, null, 0).replace(/\},\{/g, "},\n{") + "\n");
console.log(out.length, "cases");
