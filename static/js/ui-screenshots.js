/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

/**
 * UI screenshots (see scripts/ui-screenshots.py): where a document's UI
 * elements (`UI_<id>` symbols) are, in screenshots of Firefox's UI taken by
 * a Taskcluster task, by the files defining the elements
 * (`/<tree>/ui-screenshots/files/<path>.json`, loaded when a source listing
 * of such a file is shown, or for a diagram's or a UI view's element).
 *
 * - `crop(id, entry, data)`: an element's surroundings in a screenshot,
 *   cropped and scaled to fit, with the element outlined, which opens the
 *   lightbox when clicked;
 * - `lightbox(id, entries, data, index)`: the whole screenshot, scaled to fit
 *   the window, with the element outlined (and the screenshot's other
 *   screenshots of it, with the arrow keys);
 * - source listings: hovering an element's id (its definition) shows its
 *   crop, and the context menu has "Show #id in a screenshot" (see
 *   context-menu.js).
 */
var UIScreenshots = new (class UIScreenshots {
  constructor() {
    // (Files' data, by path: a promise of it, or of null if it has none.)
    this.files = new Map();
    this.hoverTimer = null;
    this.hoverCard = null;
  }

  get tree() {
    return document.getElementById("data")?.dataset.tree;
  }

  base(tree = this.tree) {
    return `/${tree}/ui-screenshots`;
  }

  /** A file's data (its elements' screenshots), or null. */
  load(path, tree = this.tree) {
    const key = `${tree}/${path}`;
    if (!this.files.has(key)) {
      this.files.set(
        key,
        fetch(`${this.base(tree)}/files/${path}.json`)
          .then(r => (r.ok ? r.json() : null))
          .catch(() => null)
      );
    }
    return this.files.get(key);
  }

  imageUrl(data, shot, tree = this.tree) {
    return `${this.base(tree)}/${data.shots[shot].image}`;
  }

  describe(id, entry, data) {
    const shot = data.shots[entry.shot];
    const where = [
      entry.popup ? `in #${entry.popup}` : null,
      entry.doc ? `in ${entry.doc}` : null,
    ].filter(Boolean);
    return `#${id}${entry.tag ? ` <${entry.tag}>` : ""} ${where.join(" ")} — ${shot.combo.join(", ")}`;
  }

  /**
   * An element's surroundings in a screenshot: its box with `pad` pixels
   * around it (clamped to the image), scaled to fit `maxWidth` by
   * `maxHeight`, with the element outlined.
   */
  crop(id, entry, data, { maxWidth = 360, maxHeight = 200, pad = 64, tree } = {}) {
    const shot = data.shots[entry.shot];
    const [iw, ih] = shot.size;
    const [x, y, w, h] = entry.rect;
    const cx = Math.max(0, x - pad);
    const cy = Math.max(0, y - pad);
    const cw = Math.min(iw, x + w + pad) - cx;
    const ch = Math.min(ih, y + h + pad) - cy;
    const scale = Math.min(1, maxWidth / cw, maxHeight / ch);
    const box = document.createElement("button");
    box.type = "button";
    box.className = "ui-shot-crop";
    box.title = `${this.describe(id, entry, data)} (click for the whole screenshot)`;
    box.style.width = `${Math.round(cw * scale)}px`;
    box.style.height = `${Math.round(ch * scale)}px`;
    box.style.backgroundImage = `url("${this.imageUrl(data, entry.shot, tree)}")`;
    box.style.backgroundSize = `${Math.round(iw * scale)}px ${Math.round(ih * scale)}px`;
    box.style.backgroundPosition = `${-Math.round(cx * scale)}px ${-Math.round(cy * scale)}px`;
    const outline = box.appendChild(document.createElement("span"));
    outline.className = "ui-shot-outline";
    outline.style.left = `${Math.round((x - cx) * scale) - 2}px`;
    outline.style.top = `${Math.round((y - cy) * scale) - 2}px`;
    outline.style.width = `${Math.round(w * scale)}px`;
    outline.style.height = `${Math.round(h * scale)}px`;
    box.addEventListener("click", event => {
      event.preventDefault();
      event.stopPropagation();
      this.lightbox(id, data.elements[id] || [entry], data, Math.max(0, (data.elements[id] || []).indexOf(entry)), tree);
    });
    return box;
  }

  /** The whole screenshot of `entries[index]`, with the element outlined. */
  lightbox(id, entries, data, index = 0, tree) {
    this.closeLightbox();
    const overlay = document.body.appendChild(document.createElement("div"));
    overlay.className = "ui-shot-lightbox";
    overlay.setAttribute("role", "dialog");
    overlay.setAttribute("aria-label", `#${id} in a screenshot`);
    const show = i => {
      overlay.textContent = "";
      const entry = entries[i];
      const shot = data.shots[entry.shot];
      const [iw, ih] = shot.size;
      const scale = Math.min(1, (window.innerWidth * 0.92) / iw, (window.innerHeight * 0.82) / ih);
      const figure = overlay.appendChild(document.createElement("figure"));
      const frame = figure.appendChild(document.createElement("div"));
      frame.className = "ui-shot-frame";
      frame.style.width = `${Math.round(iw * scale)}px`;
      frame.style.height = `${Math.round(ih * scale)}px`;
      const img = frame.appendChild(document.createElement("img"));
      img.src = this.imageUrl(data, entry.shot, tree);
      img.alt = this.describe(id, entry, data);
      img.width = Math.round(iw * scale);
      img.height = Math.round(ih * scale);
      const [x, y, w, h] = entry.rect;
      const outline = frame.appendChild(document.createElement("span"));
      outline.className = "ui-shot-outline";
      outline.style.left = `${Math.round(x * scale) - 3}px`;
      outline.style.top = `${Math.round(y * scale) - 3}px`;
      outline.style.width = `${Math.round(w * scale)}px`;
      outline.style.height = `${Math.round(h * scale)}px`;
      const caption = figure.appendChild(document.createElement("figcaption"));
      caption.textContent =
        `${this.describe(id, entry, data)}` +
        (entries.length > 1 ? ` (${i + 1} of ${entries.length}; ← →)` : "") +
        ` · screenshot of revision ${String(data.meta.revision).slice(0, 12)} ` +
        `(Taskcluster task ${data.meta.task}), whose UI may have changed since`;
      img.addEventListener("click", e => e.stopPropagation());
    };
    let current = index;
    show(current);
    const onKey = event => {
      if (event.key == "Escape") {
        this.closeLightbox();
      } else if (event.key == "ArrowRight" && entries.length > 1) {
        current = (current + 1) % entries.length;
        show(current);
      } else if (event.key == "ArrowLeft" && entries.length > 1) {
        current = (current + entries.length - 1) % entries.length;
        show(current);
      } else {
        return;
      }
      event.preventDefault();
    };
    overlay.addEventListener("click", () => this.closeLightbox());
    document.addEventListener("keydown", onKey, true);
    this.lightboxState = { overlay, onKey };
  }

  closeLightbox() {
    if (this.lightboxState) {
      this.lightboxState.overlay.remove();
      document.removeEventListener("keydown", this.lightboxState.onKey, true);
      this.lightboxState = null;
    }
  }

  /** An element's id's (by its `UI_` symbol). */
  idOf(sym) {
    return sym?.startsWith("UI_") ? sym.slice(3) : null;
  }

  /**
   * The current source listing's data, if it's a file's with any (markup's,
   * or JS's, whose template strings can have markup).
   */
  async pageData() {
    const path = document.getElementById("data")?.dataset.path;
    return path && /\.(xhtml|html|htm|xul|js|mjs)$/.test(path) ? this.load(path) : null;
  }

  /**
   * A source listing's elements' ids, which have screenshots, show their
   * crops when hovered.
   */
  async decorateSource() {
    const data = await this.pageData();
    if (!data) {
      return;
    }
    this.loadedPageData = data;
    for (const span of document.querySelectorAll("[data-symbols*='UI_']")) {
      const ids = span.dataset.symbols.split(",").map(s => this.idOf(s)).filter(Boolean);
      const id = ids.find(i => data.elements[i]?.length);
      if (!id) {
        continue;
      }
      span.classList.add("ui-shot-has");
      span.addEventListener("mouseenter", () => this.hoverSoon(span, id, data));
      span.addEventListener("mouseleave", () => this.unhoverSoon());
    }
  }

  hoverSoon(span, id, data) {
    clearTimeout(this.hoverTimer);
    this.hoverTimer = setTimeout(() => this.hover(span, id, data), 350);
  }

  unhoverSoon() {
    clearTimeout(this.hoverTimer);
    this.hoverTimer = setTimeout(() => this.hoverCard?.remove(), 300);
  }

  hover(span, id, data) {
    this.hoverCard?.remove();
    const card = document.body.appendChild(document.createElement("div"));
    card.className = "ui-shot-card";
    const entry = data.elements[id][0];
    card.appendChild(this.crop(id, entry, data));
    const caption = card.appendChild(document.createElement("div"));
    caption.className = "ui-shot-caption";
    caption.textContent = this.describe(id, entry, data);
    const rect = span.getBoundingClientRect();
    card.style.left = `${Math.round(window.scrollX + rect.left)}px`;
    card.style.top = `${Math.round(window.scrollY + rect.bottom + 4)}px`;
    card.addEventListener("mouseenter", () => clearTimeout(this.hoverTimer));
    card.addEventListener("mouseleave", () => this.unhoverSoon());
    this.hoverCard = card;
  }

  /**
   * A UI element's screenshots, for the context menu (see context-menu.js),
   * if they've loaded (the source listing's, or a diagram's elements'; see
   * `forId`).
   */
  entriesFor(sym) {
    const id = this.idOf(sym);
    if (!id) {
      return null;
    }
    const found = this.byId?.get(id);
    if (found) {
      return found;
    }
    const entries = this.loadedPageData?.elements[id] || [];
    return entries.length ? { id, entries, data: this.loadedPageData } : null;
  }

  /** The tree's elements' defining files, by id (`ids.json`). */
  ids(tree = this.tree) {
    if (!this.idsPromise) {
      this.idsPromise = fetch(`${this.base(tree)}/ids.json`)
        .then(r => (r.ok ? r.json() : {}))
        .catch(() => ({}));
    }
    return this.idsPromise;
  }

  /** An element's screenshots, by its id, through its defining file's data. */
  async forId(id, tree = this.tree) {
    const file = (await this.ids(tree))[id];
    const data = file ? await this.load(file, tree) : null;
    const entries = data?.elements[id] || [];
    if (!entries.length) {
      return null;
    }
    const found = { id, entries, data };
    (this.byId ||= new Map()).set(id, found);
    return found;
  }
})();

/**
 * A UI view (the `ui-view:` query term's; see cmd_ui_view.rs): a document's
 * screenshots (`/<tree>/ui-screenshots/documents/<path>.json`), as
 * thumbnails, and the one selected, with its elements' boxes, whose menus go
 * to an element's definition, the code it runs (a calls-from diagram, from
 * its handlers' code), what activates it (a calls-to diagram), and the tests
 * clicking it.
 */
class UIView {
  constructor(container, { tree, path }) {
    this.container = container;
    this.tree = tree;
    this.path = path;
    this.menu = null;
  }

  async render() {
    const response = await fetch(`/${this.tree}/ui-screenshots/documents/${this.path}.json`)
      .catch(() => null);
    const data = response?.ok ? await response.json() : null;
    const heading = this.container.appendChild(document.createElement("h2"));
    heading.textContent = `UI of ${this.path}`;
    if (!data || !Object.keys(data.shots).length) {
      this.container.appendChild(document.createElement("p")).textContent =
        "No screenshots show this document.";
      return;
    }
    this.data = data;
    const note = this.container.appendChild(document.createElement("p"));
    note.className = "ui-view-note";
    note.textContent =
      `${Object.keys(data.shots).length} screenshots of revision ` +
      `${String(data.meta.revision).slice(0, 12)} (Taskcluster task ${data.meta.task}), ` +
      "whose UI may have changed since. Click an element for its code.";
    this.strip = this.container.appendChild(document.createElement("div"));
    this.strip.className = "ui-view-strip";
    this.stage = this.container.appendChild(document.createElement("div"));
    this.stage.className = "ui-view-stage";
    const names = Object.keys(data.shots);
    for (const name of names) {
      const shot = data.shots[name];
      const thumb = this.strip.appendChild(document.createElement("button"));
      thumb.type = "button";
      thumb.className = "ui-view-thumb";
      thumb.title = shot.combo.join(", ");
      const img = thumb.appendChild(document.createElement("img"));
      img.loading = "lazy";
      img.src = `/${this.tree}/ui-screenshots/${shot.image}`;
      img.alt = shot.combo.join(", ");
      const label = thumb.appendChild(document.createElement("span"));
      label.textContent = shot.combo.join(", ");
      thumb.addEventListener("click", () => this.select(name, thumb));
    }
    const wanted = new URLSearchParams(location.search).get("shot");
    const first = names.includes(wanted) ? wanted : names[0];
    this.select(first, this.strip.children[names.indexOf(first)]);
    document.addEventListener("click", event => {
      if (this.menu && !this.menu.contains(event.target)) {
        this.menu.remove();
        this.menu = null;
      }
    });
  }

  select(name, thumb) {
    for (const other of this.strip.children) {
      other.classList.toggle("selected", other === thumb);
    }
    this.stage.textContent = "";
    const shot = this.data.shots[name];
    const [iw, ih] = shot.size;
    const scale = Math.min(1, (this.container.clientWidth - 16) / iw);
    const frame = this.stage.appendChild(document.createElement("div"));
    frame.className = "ui-shot-frame";
    frame.style.width = `${Math.round(iw * scale)}px`;
    frame.style.height = `${Math.round(ih * scale)}px`;
    const img = frame.appendChild(document.createElement("img"));
    img.src = `/${this.tree}/ui-screenshots/${shot.image}`;
    img.width = Math.round(iw * scale);
    img.height = Math.round(ih * scale);
    img.alt = shot.combo.join(", ");
    // (Smaller boxes last, on top, so that an element inside another can be
    // clicked.)
    const elements = [...(this.data.elements[name] || [])].sort(
      (a, b) => b.rect[2] * b.rect[3] - a.rect[2] * a.rect[3]
    );
    for (const element of elements) {
      const [x, y, w, h] = element.rect;
      const box = frame.appendChild(document.createElement("button"));
      box.type = "button";
      box.className = "ui-view-box";
      box.title = `#${element.id}${element.tag ? ` <${element.tag}>` : ""}`;
      box.style.left = `${Math.round(x * scale)}px`;
      box.style.top = `${Math.round(y * scale)}px`;
      box.style.width = `${Math.max(4, Math.round(w * scale))}px`;
      box.style.height = `${Math.max(4, Math.round(h * scale))}px`;
      box.addEventListener("click", event => {
        event.stopPropagation();
        this.showMenu(element, box);
      });
    }
  }

  query(q) {
    return `/${this.tree}/query/default?q=${encodeURIComponent(q)}`;
  }

  showMenu(element, box) {
    this.menu?.remove();
    const menu = document.body.appendChild(document.createElement("ul"));
    menu.className = "ui-view-menu";
    const sym = `UI_${element.id}`;
    const item = (text, href) => {
      const li = menu.appendChild(document.createElement("li"));
      const a = li.appendChild(document.createElement("a"));
      a.href = href;
      a.textContent = text;
    };
    const header = menu.appendChild(document.createElement("li"));
    header.className = "ui-view-menu-header";
    header.textContent = `#${element.id}${element.tag ? ` <${element.tag}>` : ""}` +
      (element.popup ? ` in #${element.popup}` : "");
    for (const [file, line] of element.defs || []) {
      item(`Go to its definition in ${file.split("/").pop()}`,
           `/${this.tree}/source/${file}${line ? `#${line}` : ""}`);
    }
    item("Its definitions and uses", this.query(`symbol:${sym}`));
    item("The code it runs (calls from it)", this.query(`calls-from-sym:'${sym}' depth:4`));
    item("What activates it (calls to it)", this.query(`calls-to-sym:'${sym}' depth:6`));
    item("Tests clicking it", this.query(`symbol:${sym} path:test context:4`));
    item("Tests clicking it, as a diagram",
         this.query(`calls-to-sym:'${sym}' include-tests:true depth:2`));
    const rect = box.getBoundingClientRect();
    menu.style.left = `${Math.round(window.scrollX + rect.left)}px`;
    menu.style.top = `${Math.round(window.scrollY + rect.bottom + 2)}px`;
    this.menu = menu;
  }
}

window.addEventListener("DOMContentLoaded", () => {
  if (typeof UI_VIEW != "undefined" && document.getElementById("ui-view")) {
    new UIView(document.getElementById("ui-view"), UI_VIEW).render();
  } else if (typeof GRAPH_INPUT != "undefined" || document.querySelector("svg [data-symbols]")) {
    // (A diagram's UI elements' screenshots, for their nodes' context menus'
    // "Show #id in a screenshot": an interactive one's, by its input, or an
    // SVG one's, by its nodes' symbols.)
    const ids = new Set(
      typeof GRAPH_INPUT != "undefined"
        ? (JSON.stringify(GRAPH_INPUT).match(/"UI_[^"\\]+"/g) || []).map(s => s.slice(4, -1))
        : [...document.querySelectorAll("svg [data-symbols*='UI_']")].flatMap(node =>
            node.dataset.symbols.split(",").filter(s => s.startsWith("UI_")).map(s => s.slice(3)))
    );
    for (const id of [...ids].slice(0, 64)) {
      UIScreenshots.forId(id);
    }
  } else if (document.getElementById("data")?.dataset.path) {
    UIScreenshots.decorateSource();
  }
});
