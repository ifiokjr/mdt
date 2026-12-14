/**
 * Builds the static website for GitHub Pages: the landing page plus every
 * page listed in `docs/src/SUMMARY.md`, rendered with `marked` and
 * highlighted with `shiki`.
 *
 * `SUMMARY.md` stays the single source of truth for navigation, so the same
 * docs still build with mdBook. Old `/book/...` URLs are kept alive with
 * redirect stubs.
 *
 * Usage: `pnpm site:build [outDir]` (defaults to `site/`).
 */

import { cp, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { Marked, type Tokens } from "marked";
import {
	type BundledLanguage,
	createHighlighter,
	type Highlighter,
} from "shiki";
import { Rolldown } from "tsdown";

const root = path.resolve(
	path.dirname(fileURLToPath(import.meta.url)),
	"../..",
);
const docsSource = path.join(root, "docs/src");
const staticDir = path.join(root, "scripts/site/static");
const outDir = path.resolve(root, process.argv[2] ?? "site");

const repoUrl = "https://github.com/ifiokjr/mdt";
const siteUrl = "https://ifiokjr.github.io/mdt";
const fontsUrl =
	"https://fonts.googleapis.com/css2?family=DM+Mono:wght@400;500&family=Instrument+Serif:ital@0;1&family=Schibsted+Grotesk:wght@400;500;600;700&display=swap";
const languages = [
	"markdown",
	"rust",
	"shellscript",
	"toml",
	"json",
	"yaml",
	"typescript",
	"python",
	"go",
	"dart",
	"html",
];
const knownLanguages = new Set(languages);
const languageAliases: Record<string, string> = {
	sh: "shellscript",
	bash: "shellscript",
	md: "markdown",
	ts: "typescript",
};

/** A page from `SUMMARY.md`. `source` is relative to `docs/src`. */
interface DocPage {
	title: string;
	section: string;
	source: string;
	/** Output path relative to the site root, e.g. `docs/guide/transformers.html`. */
	output: string;
}

interface Heading {
	depth: number;
	text: string;
	id: string;
}

interface SearchEntry {
	title: string;
	section: string;
	url: string;
	headings: string[];
	text: string;
}

/** Maps a markdown source path to its output path under `docs/`. */
function outputFor(source: string): string {
	const html = source === "readme.md"
		? "index.html"
		: source.replace(/\.md$/, ".html");
	return path.posix.join("docs", html);
}

function parseSummary(summary: string): DocPage[] {
	const pages: DocPage[] = [];
	let section = "Introduction";

	for (const line of summary.split("\n")) {
		const heading = /^#\s+(.+)$/.exec(line);
		if (heading && heading[1] !== "Summary") {
			section = heading[1].trim();
			continue;
		}

		const link = /^\s*(?:-\s+)?\[([^\]]+)\]\(\.\/([^)]+\.md)\)/.exec(line);
		if (!link) continue;

		const source = link[2];
		pages.push({ title: link[1], section, source, output: outputFor(source) });
	}

	return pages;
}

function groupSections(pages: DocPage[]): Array<[string, DocPage[]]> {
	const sections = new Map<string, DocPage[]>();
	for (const entry of pages) {
		const list = sections.get(entry.section);
		if (list) {
			list.push(entry);
		} else {
			sections.set(entry.section, [entry]);
		}
	}
	return [...sections];
}

function slugify(text: string): string {
	return text
		.toLowerCase()
		.replace(/<[^>]+>/g, "")
		.replace(/[`*_]/g, "")
		.replace(/&[a-z]+;/g, "")
		.replace(/[^\p{L}\p{N}\s-]/gu, "")
		.trim()
		.replace(/\s+/g, "-");
}

function escapeHtml(text: string): string {
	return text.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;")
		.replace(/"/g, "&quot;");
}

function escapeCodeHtml(text: string): string {
	return text.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
}

function compactHex(color: string): string {
	const lower = color.toLowerCase();
	if (
		/^#[0-9a-f]{6}$/.test(lower) &&
		lower[1] === lower[2] &&
		lower[3] === lower[4] &&
		lower[5] === lower[6]
	) {
		return `#${lower[1]}${lower[3]}${lower[5]}`;
	}
	return lower;
}

class ShikiStyles {
	defaultLight = "";
	defaultDark = "";
	private readonly classes = new Map<string, string>();

	setDefault(rootStyle: string | false | undefined): void {
		if (this.defaultLight || !rootStyle) return;
		const light = /--shiki-light:\s*([^;]+)/.exec(rootStyle)?.[1]?.trim();
		const dark = /--shiki-dark:\s*([^;]+)/.exec(rootStyle)?.[1]?.trim();
		if (light && dark) {
			this.defaultLight = compactHex(light);
			this.defaultDark = compactHex(dark);
		}
	}

	register(light: string, dark: string): string | null {
		const l = compactHex(light);
		const d = compactHex(dark);
		if (l === this.defaultLight && d === this.defaultDark) {
			return null;
		}
		const key = `${l},${d}`;
		let cls = this.classes.get(key);
		if (!cls) {
			cls = `s${this.classes.size}`;
			this.classes.set(key, cls);
		}
		return cls;
	}

	toCss(): string {
		const rules: string[] = [];
		if (this.defaultLight && this.defaultDark) {
			rules.push(
				`.shiki{color:light-dark(${this.defaultLight},${this.defaultDark})}`,
			);
		}
		for (const [colors, cls] of this.classes) {
			rules.push(`.${cls}{color:light-dark(${colors})}`);
		}
		return rules.join("");
	}
}

function highlightCode(
	highlighter: Highlighter,
	styles: ShikiStyles,
	text: string,
	lang: string,
): string {
	const resolvedLang: BundledLanguage | "text" = knownLanguages.has(lang)
		? (lang as BundledLanguage)
		: "text";
	const { tokens, rootStyle } = highlighter.codeToTokens(text, {
		lang: resolvedLang,
		themes: { light: "github-light", dark: "vitesse-dark" },
		defaultColor: false,
	});
	styles.setDefault(rootStyle);

	const lines = tokens.map((line) => {
		let out = "";
		let openClass: string | null = null;

		for (const token of line) {
			if (!token.content) continue;
			let cls: string | null = null;
			if (token.content.trim().length > 0 && token.htmlStyle) {
				const light = token.htmlStyle["--shiki-light"];
				const dark = token.htmlStyle["--shiki-dark"];
				if (light && dark) {
					cls = styles.register(light, dark);
				}
			}

			if (cls !== openClass) {
				if (openClass !== null) out += "</span>";
				if (cls !== null) out += `<span class="${cls}">`;
				openClass = cls;
			}
			out += escapeCodeHtml(token.content);
		}

		if (openClass !== null) out += "</span>";
		return out;
	});

	return `<pre class="shiki" tabindex="0"><code>${
		lines.join("\n")
	}</code></pre>`;
}

function escapeRegex(text: string): string {
	return text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

/** Strips markdown and HTML so a page can be indexed for search. */
function plainText(markdown: string): string {
	return markdown
		.replace(/<!--[\s\S]*?-->/g, " ")
		.replace(/```[\s\S]*?```/g, " ")
		.replace(/<[^>]+>/g, " ")
		.replace(/!?\[([^\]]*)\]\([^)]*\)/g, "$1")
		.replace(/[#>*_`|-]+/g, " ")
		.replace(/\s+/g, " ")
		.trim();
}

/** Lightweight, string- and calc()-safe CSS minifier. */
function minifyCss(css: string): string {
	let out = "";
	let i = 0;
	let pendingSpace = false;

	while (i < css.length) {
		const ch = css[i];

		// Strip /* ... */ comments.
		if (ch === "/" && css[i + 1] === "*") {
			const end = css.indexOf("*/", i + 2);
			i = end < 0 ? css.length : end + 2;
			continue;
		}

		// Preserve quoted strings verbatim (including data: URIs).
		if (ch === '"' || ch === "'") {
			if (
				pendingSpace &&
				out.length > 0 &&
				!/[\s{}:;,>(]/.test(out[out.length - 1])
			) {
				out += " ";
			}
			pendingSpace = false;
			let j = i + 1;
			while (j < css.length) {
				if (css[j] === "\\") {
					j += 2;
				} else if (css[j] === ch) {
					j++;
					break;
				} else {
					j++;
				}
			}
			out += css.slice(i, j);
			i = j;
			continue;
		}

		if (/\s/.test(ch)) {
			pendingSpace = true;
			i++;
			continue;
		}

		// Strip whitespace around punctuation where safe. Keep spaces before ':'
		// (descendant combinator in `.prose :not(...)`) and around '+'/'-' (`calc()`).
		if (ch === "{" || ch === "}" || ch === ";" || ch === "," || ch === ">") {
			if (ch === "}" && out.endsWith(";")) {
				out = out.slice(0, -1);
			}
			pendingSpace = false;
			out += ch;
			i++;
			continue;
		}

		if (
			pendingSpace &&
			out.length > 0 &&
			!/[\s{}:;,>(]/.test(out[out.length - 1])
		) {
			out += " ";
		}
		pendingSpace = false;
		out += ch;
		i++;
	}

	return out;
}

async function minifyJs(entryPath: string): Promise<string> {
	const bundle = await Rolldown.rolldown({ input: entryPath });
	try {
		const { output } = await bundle.generate({ format: "iife", minify: true });
		const chunk = output[0];
		if (!chunk || !("code" in chunk)) {
			throw new Error(`failed to minify ${entryPath}`);
		}
		return chunk.code;
	} finally {
		await bundle.close();
	}
}

/** Resolves a relative markdown link from `fromSource` into a site-relative href. */
function rewriteHref(
	href: string,
	fromSource: string,
	fromOutput: string,
): string {
	if (/^[a-z]+:|^#|^\//i.test(href)) return href;

	const [target, hash] = href.split("#");
	if (!target.endsWith(".md")) return href;

	const targetSource = path.posix.normalize(
		path.posix.join(path.posix.dirname(fromSource), target),
	);
	const targetOutput = outputFor(targetSource);
	const relative = path.posix.relative(
		path.posix.dirname(fromOutput),
		targetOutput,
	);
	return hash ? `${relative}#${hash}` : relative;
}

function createMarkdownRenderer(highlighter: Highlighter, styles: ShikiStyles) {
	let currentPage: DocPage;
	let currentHeadings: Heading[] = [];
	let currentSeen = new Map<string, number>();

	const marked = new Marked({ gfm: true });
	marked.use({
		renderer: {
			heading(token: Tokens.Heading) {
				const inner = this.parser.parseInline(token.tokens);
				const base = slugify(token.text) || "section";
				const count = currentSeen.get(base) ?? 0;
				currentSeen.set(base, count + 1);
				const id = count === 0 ? base : `${base}-${count}`;
				if (token.depth === 2 || token.depth === 3) {
					currentHeadings.push({
						depth: token.depth,
						text: inner.replace(/<[^>]+>/g, ""),
						id,
					});
				}
				if (token.depth === 1) return `<h1>${inner}</h1>\n`;
				return `<h${token.depth} id="${id}"><a class="anchor" href="#${id}" aria-hidden="true">#</a>${inner}</h${token.depth}>\n`;
			},
			code(token: Tokens.Code) {
				const requested = (token.lang ?? "").trim().split(/\s+/)[0];
				const lang = languageAliases[requested] ?? requested;
				const highlighted = highlightCode(highlighter, styles, token.text, lang);
				const label = requested && requested !== "text"
					? `<span class="code-lang">${escapeHtml(requested)}</span>`
					: "";
				return `<div class="code">${label}<button class="copy" type="button" aria-label="Copy code">Copy</button>${highlighted}</div>\n`;
			},
			link(token: Tokens.Link) {
				const href = rewriteHref(
					token.href,
					currentPage.source,
					currentPage.output,
				);
				const inner = this.parser.parseInline(token.tokens);
				const external = /^https?:/.test(href) ? ' rel="noopener"' : "";
				const title = token.title ? ` title="${escapeHtml(token.title)}"` : "";
				return `<a href="${escapeHtml(href)}"${title}${external}>${inner}</a>`;
			},
			table(token: Tokens.Table) {
				const head = token.header.map((cell) =>
					`<th>${this.parser.parseInline(cell.tokens)}</th>`
				).join("");
				const body = token.rows
					.map((row) =>
						`<tr>${
							row.map((cell) =>
								`<td>${this.parser.parseInline(cell.tokens)}</td>`
							).join("")
						}</tr>`
					)
					.join("\n");
				return `<div class="table"><table><thead><tr>${head}</tr></thead><tbody>${body}</tbody></table></div>\n`;
			},
		},
	});

	return function renderMarkdown(
		markdown: string,
		page: DocPage,
	): { html: string; headings: Heading[] } {
		currentPage = page;
		currentHeadings = [];
		currentSeen = new Map<string, number>();
		const html = marked.parse(markdown, { async: false });
		return { html, headings: currentHeadings };
	};
}

/** The shared top bar. `base` is the relative path back to the site root. */
function topBar(base: string, active: "home" | "docs"): string {
	return `<header class="topbar">
	<div class="topbar-inner">
		<a class="brand" href="${base}index.html" aria-label="mdt home">
			<img src="${base}assets/mdt-mark.svg" alt="" width="30" height="30">
			<span>mdt</span>
		</a>
		<nav class="topnav" aria-label="Primary">
			<a href="${base}docs/index.html"${
		active === "docs" ? ' aria-current="page"' : ""
	}>Docs</a>
			<a href="${base}docs/getting-started/quick-start.html">Quick start</a>
			<a href="${base}docs/reference/cli.html">CLI</a>
			<a href="${repoUrl}" rel="noopener">GitHub</a>
		</nav>
		<button class="search-trigger" type="button" data-search-open aria-label="Search the docs">
			<svg viewBox="0 0 20 20" width="15" height="15" aria-hidden="true"><circle cx="8.5" cy="8.5" r="5.5" fill="none" stroke="currentColor" stroke-width="2"/><path d="M13 13l4.5 4.5" stroke="currentColor" stroke-width="2" stroke-linecap="round"/></svg>
			<span>Search</span><kbd>/</kbd>
		</button>
		<button class="theme-toggle" type="button" data-theme-toggle aria-label="Toggle dark mode">
			<svg viewBox="0 0 20 20" width="16" height="16" aria-hidden="true"><path d="M10 2a8 8 0 1 0 0 16z" fill="currentColor"/><circle cx="10" cy="10" r="7.25" fill="none" stroke="currentColor" stroke-width="1.5"/></svg>
		</button>
	</div>
</header>`;
}

function searchDialog(base: string): string {
	return `<dialog class="search" data-search data-base="${base}" aria-label="Search the docs">
	<form method="dialog" class="search-box">
		<input type="search" placeholder="Search the docs…" aria-label="Search the docs" autocomplete="off" spellcheck="false" data-search-input>
		<button type="submit" class="search-close" aria-label="Close search">esc</button>
	</form>
	<ol class="search-results" data-search-results></ol>
</dialog>`;
}

function head(
	title: string,
	description: string,
	base: string,
	canonical: string,
): string {
	return `<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>${escapeHtml(title)}</title>
<meta name="description" content="${escapeHtml(description)}">
<meta property="og:title" content="${escapeHtml(title)}">
<meta property="og:description" content="${escapeHtml(description)}">
<meta property="og:image" content="${siteUrl}/assets/og.png">
<meta property="og:url" content="${siteUrl}/${canonical}">
<meta name="twitter:card" content="summary_large_image">
<link rel="canonical" href="${siteUrl}/${canonical}">
<link rel="icon" href="${base}assets/mdt-icon.svg" type="image/svg+xml">
<link rel="preconnect" href="https://fonts.googleapis.com">
<link rel="preconnect" href="https://fonts.gstatic.com" crossorigin>
<link rel="stylesheet" href="${fontsUrl}" media="print" onload="this.media='all'">
<noscript><link rel="stylesheet" href="${fontsUrl}"></noscript>
<script>try{const t=localStorage.getItem("mdt-theme");if(t)document.documentElement.dataset.theme=t}catch{}</script>
<link rel="stylesheet" href="${base}assets/style.css">
<script src="${base}assets/app.js" defer></script>`;
}

function renderDocPage(
	page: DocPage,
	index: number,
	pages: DocPage[],
	sections: Array<[string, DocPage[]]>,
	body: string,
	headings: Heading[],
	description: string,
): string {
	const depth = page.output.split("/").length - 1;
	const base = "../".repeat(depth);
	const previous = pages[index - 1];
	const next = pages[index + 1];
	const pageDir = path.posix.dirname(page.output);
	const href = (target: DocPage) => path.posix.relative(pageDir, target.output);

	const sidebar = sections
		.map(([section, entries]) => {
			const links = entries
				.map((entry) =>
					`<li><a href="${href(entry)}"${
						entry === page ? ' aria-current="page"' : ""
					}>${escapeHtml(entry.title)}</a></li>`
				)
				.join("");
			return `<div class="side-group"><p class="side-title">${
				escapeHtml(section)
			}</p><ul>${links}</ul></div>`;
		})
		.join("\n");

	const toc = headings.length > 1
		? `<aside class="toc" aria-label="On this page"><p class="side-title">On this page</p><ul>${
			headings.map((h) =>
				`<li class="toc-${h.depth}"><a href="#${h.id}">${
					escapeHtml(h.text)
				}</a></li>`
			).join("")
		}</ul></aside>`
		: `<aside class="toc" aria-hidden="true"></aside>`;

	const pager = `<nav class="pager" aria-label="Pagination">${
		previous
			? `<a class="pager-prev" href="${href(previous)}"><span>Previous</span>${
				escapeHtml(previous.title)
			}</a>`
			: "<span></span>"
	}${
		next
			? `<a class="pager-next" href="${href(next)}"><span>Next</span>${
				escapeHtml(next.title)
			}</a>`
			: "<span></span>"
	}</nav>`;

	return `<!doctype html>
<html lang="en">
<head>
${head(`${page.title} · mdt`, description, base, page.output)}
</head>
<body>
<a class="skip" href="#content">Skip to content</a>
${topBar(base, "docs")}
<div class="docs">
	<button class="side-toggle" type="button" data-side-toggle aria-expanded="false" aria-controls="sidebar">Menu</button>
	<nav class="sidebar" id="sidebar" aria-label="Documentation">${sidebar}</nav>
	<main class="article" id="content">
		<p class="crumb">${escapeHtml(page.section)}</p>
		<article class="prose">${body}</article>
		<p class="edit"><a href="${repoUrl}/edit/main/docs/src/${page.source}" rel="noopener">Edit this page on GitHub</a></p>
		${pager}
	</main>
	${toc}
</div>
${searchDialog(base)}
</body>
</html>
`;
}

function redirectStub(target: string): string {
	return `<!doctype html><meta charset="utf-8"><title>Moved</title><meta http-equiv="refresh" content="0; url=${target}"><link rel="canonical" href="${target}"><a href="${target}">This page moved.</a>\n`;
}

async function readVersion(): Promise<string> {
	const cargo = await readFile(path.join(root, "Cargo.toml"), "utf8");
	const match = /^version\s*=\s*"([^"]+)"/m.exec(cargo);
	if (!match) {
		throw new Error("could not find the workspace version in Cargo.toml");
	}
	return match[1];
}

async function write(file: string, contents: string): Promise<void> {
	await mkdir(path.dirname(file), { recursive: true });
	await writeFile(file, contents);
}

async function main(): Promise<void> {
	const [
		highlighter,
		summary,
		version,
		landing,
		notFound,
		rawCss,
		minifiedJs,
	] = await Promise.all([
		createHighlighter({
			themes: ["github-light", "vitesse-dark"],
			langs: languages,
		}),
		readFile(path.join(docsSource, "SUMMARY.md"), "utf8"),
		readVersion(),
		readFile(path.join(staticDir, "index.html"), "utf8"),
		readFile(path.join(staticDir, "404.html"), "utf8"),
		readFile(path.join(staticDir, "style.css"), "utf8"),
		minifyJs(path.join(staticDir, "app.js")),
		rm(outDir, { recursive: true, force: true }),
	]);

	const pages = parseSummary(summary);
	const sections = groupSections(pages);
	const styles = new ShikiStyles();
	const renderMarkdown = createMarkdownRenderer(highlighter, styles);

	const [rawPages] = await Promise.all([
		Promise.all(
			pages.map((page) => readFile(path.join(docsSource, page.source), "utf8")),
		),
		mkdir(path.join(outDir, "assets"), { recursive: true }),
	]);

	const search: SearchEntry[] = [];
	const writes: Array<Promise<void>> = [];

	for (let i = 0; i < pages.length; i++) {
		const page = pages[i];
		const raw = rawPages[i];
		// The introduction opens with a centred logo for GitHub; the site has its own.
		const markdown = raw.replace(/^<p align="center">.*<\/p>\s*/, "");
		const { html, headings } = renderMarkdown(markdown, page);
		const text = plainText(markdown);
		const stripped = text.replace(
			new RegExp(`^${escapeRegex(page.title)}\\s*`),
			"",
		);
		const description = stripped.length > 155
			? stripped.slice(0, 155).replace(/\s\S*$/, "…")
			: stripped;

		writes.push(
			write(
				path.join(outDir, page.output),
				renderDocPage(page, i, pages, sections, html, headings, description),
			),
			write(
				path.join(outDir, page.output.replace(/^docs\//, "book/")),
				redirectStub(`${siteUrl}/${page.output}`),
			),
		);
		search.push({
			title: page.title,
			section: page.section,
			url: page.output,
			headings: headings.map((h) => h.text),
			text: text.slice(0, 4000),
		});
	}

	writes.push(
		write(
			path.join(outDir, "index.html"),
			landing.replaceAll("{{version}}", version).replace(
				"{{search}}",
				searchDialog(""),
			),
		),
		write(path.join(outDir, "404.html"), notFound),
		write(path.join(outDir, "assets/search.json"), JSON.stringify(search)),
		write(
			path.join(outDir, "assets/style.css"),
			minifyCss(rawCss) + styles.toCss(),
		),
		write(path.join(outDir, "assets/app.js"), minifiedJs),
		cp(path.join(staticDir, "og.png"), path.join(outDir, "assets/og.png")),
		cp(
			path.join(root, "assets/mdt-mark.svg"),
			path.join(outDir, "assets/mdt-mark.svg"),
		),
		cp(
			path.join(root, "assets/mdt-icon.svg"),
			path.join(outDir, "assets/mdt-icon.svg"),
		),
	);

	await Promise.all(writes);
	highlighter.dispose();

	console.log(
		`built ${pages.length} docs pages (mdt ${version}) into ${
			path.relative(root, outDir) || "."
		}`,
	);
}

await main();
