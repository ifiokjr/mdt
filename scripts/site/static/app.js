// mdt website behaviour: theme, copy buttons, search, docs navigation, and the
// landing-page sync playground. No dependencies.

const root = document.documentElement;
const copyTimers = new WeakMap();

function copyText(button, text, onCopied) {
	if (!navigator.clipboard?.writeText) return;
	void navigator.clipboard.writeText(text).then(
		() => {
			clearTimeout(copyTimers.get(button));
			button.dataset.copied = "";
			onCopied?.(true);
			copyTimers.set(
				button,
				setTimeout(() => {
					delete button.dataset.copied;
					onCopied?.(false);
				}, 1600),
			);
		},
		() => {
			// Clipboard writes can fail in insecure contexts or when permission is denied.
		},
	);
}

// ─── theme ─────────────────────────────────────────────────

function currentTheme() {
	if (root.dataset.theme) return root.dataset.theme;
	return matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
}

for (const button of document.querySelectorAll("[data-theme-toggle]")) {
	button.addEventListener("click", () => {
		const next = currentTheme() === "dark" ? "light" : "dark";
		root.dataset.theme = next;
		try {
			localStorage.setItem("mdt-theme", next);
		} catch {
			// Storage can be unavailable (private mode); the toggle still works for this page.
		}
	});
}

// ─── copy buttons ──────────────────────────────────────────

for (const button of document.querySelectorAll("[data-copy]")) {
	button.addEventListener("click", () => copyText(button, button.dataset.copy));
}

for (const button of document.querySelectorAll(".code .copy")) {
	button.addEventListener("click", () => {
		const code = button.parentElement?.querySelector("pre code");
		if (!code) return;
		copyText(button, code.innerText, (copied) => {
			button.textContent = copied ? "Copied" : "Copy";
		});
	});
}

// ─── docs sidebar and table of contents ────────────────────

const sideToggle = document.querySelector("[data-side-toggle]");
if (sideToggle) {
	const sidebar = document.getElementById("sidebar");
	sideToggle.addEventListener("click", () => {
		const open = sidebar.classList.toggle("open");
		sideToggle.setAttribute("aria-expanded", String(open));
	});
}

// Keep the current page visible in a long sidebar without scrolling the window.
const current = document.querySelector(".sidebar a[aria-current]");
if (current) {
	const sidebar = current.closest(".sidebar");
	sidebar.scrollTop = current.offsetTop - sidebar.clientHeight / 2;
}

const tocLinks = [...document.querySelectorAll(".toc a")];
if (tocLinks.length) {
	const byId = new Map(
		tocLinks.map((link) => [decodeURIComponent(link.hash.slice(1)), link]),
	);
	const observer = new IntersectionObserver(
		(entries) => {
			const visible = entries.filter((entry) => entry.isIntersecting);
			if (!visible.length) return;
			for (const link of tocLinks) link.classList.remove("active");
			byId.get(visible[0].target.id)?.classList.add("active");
		},
		{ rootMargin: "-70px 0px -70% 0px" },
	);
	for (const id of byId.keys()) {
		const heading = document.getElementById(id);
		if (heading) observer.observe(heading);
	}
}

// ─── search ────────────────────────────────────────────────

const dialog = document.querySelector("[data-search]");
if (dialog) {
	const input = dialog.querySelector("[data-search-input]");
	const results = dialog.querySelector("[data-search-results]");
	const base = dialog.dataset.base;
	let index = null;
	let loading = null;
	let loadError = false;
	let selected = 0;

	const escape = (text) =>
		text.replace(
			/[&<>"]/g,
			(c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c],
		);
	const escapeRegex = (text) => text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

	function buildHighlightRegex(terms) {
		if (!terms.length) return null;
		const unique = [...new Set(terms)].sort((a, b) => b.length - a.length);
		return new RegExp(`(${unique.map(escapeRegex).join("|")})`, "gi");
	}

	function highlight(text, regex) {
		if (!regex) return escape(text);
		let out = "";
		let last = 0;
		regex.lastIndex = 0;
		for (const match of text.matchAll(regex)) {
			const start = match.index;
			out += escape(text.slice(last, start));
			out += `<mark>${escape(match[0])}</mark>`;
			last = start + match[0].length;
		}
		return out + escape(text.slice(last));
	}

	async function loadIndex() {
		if (index) return index;
		if (!loading) {
			loadError = false;
			loading = fetch(`${base}assets/search.json`)
				.then((response) => {
					if (!response.ok) {
						throw new Error(`HTTP ${response.status}`);
					}
					return response.json();
				})
				.then((entries) => {
					index = entries.map((page) => ({
						...page,
						titleLower: page.title.toLowerCase(),
						headingsLower: page.headings.join(" ").toLowerCase(),
						textLower: page.text.toLowerCase(),
					}));
					return index;
				})
				.catch(() => {
					loadError = true;
					loading = null;
					return null;
				});
		}
		return loading;
	}

	async function open() {
		if (!dialog.open) dialog.showModal();
		input.select();
		if (!index) {
			results.innerHTML = '<li class="search-empty">Loading search index…</li>';
			await loadIndex();
		}
		render();
	}

	function snippet(page, term) {
		const at = page.textLower.indexOf(term);
		if (at < 0) return page.text.slice(0, 120);
		const start = Math.max(0, at - 40);
		return (start > 0 ? "…" : "") + page.text.slice(start, start + 140);
	}

	function render() {
		if (!index) {
			if (loadError) {
				results.innerHTML =
					'<li class="search-empty">Search index is unavailable.</li>';
			}
			return;
		}

		const query = input.value.trim().toLowerCase();
		const terms = query.split(/\s+/).filter(Boolean);
		const regex = buildHighlightRegex(terms);
		let matches;

		if (!terms.length) {
			matches = index.slice(0, 8).map((page) => ({
				page,
				text: page.text.slice(0, 120),
			}));
		} else {
			matches = [];
			for (const page of index) {
				let score = 0;
				let matchedAll = true;
				for (const term of terms) {
					const inTitle = page.titleLower.includes(term);
					const inHeadings = page.headingsLower.includes(term);
					if (inTitle) score += 10;
					if (inHeadings) score += 4;
					const firstHit = page.textLower.indexOf(term);
					if (firstHit >= 0) {
						let count = 1;
						let pos = firstHit + term.length;
						while (
							count < 6 &&
							(pos = page.textLower.indexOf(term, pos)) >= 0
						) {
							count++;
							pos += term.length;
						}
						score += 1 + count * 0.3;
					} else if (!inTitle && !inHeadings) {
						matchedAll = false;
						break;
					}
				}
				if (matchedAll) {
					matches.push({ page, score, text: snippet(page, terms[0]) });
				}
			}
			matches.sort((a, b) => b.score - a.score);
			matches = matches.slice(0, 12);
		}

		selected = 0;
		if (!matches.length) {
			results.innerHTML = `<li class="search-empty">Nothing matches “${
				escape(query)
			}”.</li>`;
			return;
		}
		results.innerHTML = matches
			.map(
				({ page, text }, i) =>
					`<li><a href="${base}${page.url}"${
						i === 0 ? ' aria-selected="true"' : ""
					}><small>${escape(page.section)}</small><strong>${
						highlight(page.title, regex)
					}</strong><p>${highlight(text, regex)}</p></a></li>`,
			)
			.join("");
	}

	function move(step) {
		const links = [...results.querySelectorAll("a")];
		if (!links.length) return;
		links[selected]?.removeAttribute("aria-selected");
		selected = (selected + step + links.length) % links.length;
		links[selected].setAttribute("aria-selected", "true");
		links[selected].scrollIntoView({ block: "nearest" });
	}

	input.addEventListener("input", render);
	input.addEventListener("keydown", (event) => {
		if (event.key === "ArrowDown") move(1);
		else if (event.key === "ArrowUp") move(-1);
		else if (event.key === "Enter") {
			event.preventDefault();
			results.querySelectorAll("a")[selected]?.click();
			return;
		} else return;
		event.preventDefault();
	});
	dialog.addEventListener("click", (event) => {
		if (event.target === dialog) dialog.close();
	});
	for (const trigger of document.querySelectorAll("[data-search-open]")) {
		trigger.addEventListener("click", open);
	}
	document.addEventListener("keydown", (event) => {
		const typing = /^(INPUT|TEXTAREA|SELECT)$/.test(
			document.activeElement?.tagName ?? "",
		);
		if (
			(event.key === "/" && !typing) ||
			(event.key === "k" && (event.metaKey || event.ctrlKey))
		) {
			event.preventDefault();
			void open();
		}
	});
}

// ─── language tabs ─────────────────────────────────────────

const langs = document.querySelector("[data-langs]");
if (langs) {
	const tabs = [...langs.querySelectorAll("[data-lang]")];
	for (const tab of tabs) {
		tab.addEventListener("click", () => {
			for (const other of tabs) {
				other.setAttribute("aria-selected", String(other === tab));
			}
			for (const panel of langs.querySelectorAll("[data-lang-panel]")) {
				panel.hidden = panel.dataset.langPanel !== tab.dataset.lang;
			}
		});
	}
}

// ─── playground: a provider and three consumers ────────────

const playground = document.querySelector("[data-playground]");
if (playground) {
	const source = playground.querySelector("[data-source]");
	const status = playground.querySelector("[data-status]");
	const syncButton = playground.querySelector("[data-sync]");
	const copies = [...playground.querySelectorAll("[data-copy-kind]")].map(
		(el) => ({
			el,
			kind: el.dataset.copyKind,
			body: el.querySelector("[data-body]"),
			startTimer: 0,
			endTimer: 0,
		}),
	);

	// The same transformers the consumer tags show, applied to the provider text.
	const transforms = {
		markdown: (text) => text,
		rust: (text) =>
			text.trim().split("\n").map((line) => (line ? `//! ${line}` : "//!"))
				.join("\n"),
		fence: (text) => "```text\n" + text.trim() + "\n```",
	};

	let synced = source.value;
	let renderedSynced = null;
	let renderedDrift = null;

	function paint(stamp) {
		const drift = source.value !== synced;
		const driftChanged = renderedDrift !== drift;
		if (driftChanged) {
			renderedDrift = drift;
			playground.dataset.state = drift ? "drift" : "synced";
			status.textContent = drift
				? `Check failed. ${copies.length} consumer block(s) are out of date. Run \`mdt update\`.`
				: "Check passed: all consumer blocks are up to date.";
		}

		const contentChanged = renderedSynced !== synced;
		if (contentChanged) {
			renderedSynced = synced;
		}

		copies.forEach((copy, i) => {
			if (contentChanged) {
				copy.body.textContent = transforms[copy.kind](synced);
			}
			if (driftChanged) {
				copy.el.classList.toggle("stale", drift);
			}
			if (!stamp) return;
			clearTimeout(copy.startTimer);
			clearTimeout(copy.endTimer);
			copy.el.classList.remove("stamped");
			copy.startTimer = setTimeout(() => {
				copy.el.classList.add("stamped");
				copy.endTimer = setTimeout(() => {
					copy.el.classList.remove("stamped");
				}, 900);
			}, i * 110);
		});
	}

	source.addEventListener("input", () => paint(false));
	syncButton.addEventListener("click", () => {
		const changed = source.value !== synced;
		synced = source.value;
		paint(changed);
	});
	source.addEventListener("keydown", (event) => {
		if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
			syncButton.click();
		}
	});

	paint(false);
}
