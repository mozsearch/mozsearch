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

  /**
   * An element's name, by its key: `#id`, or, for an element without an id,
   * its Fluent id (`l10n:<id>`, see scripts/ui-screenshots.py's
   * `element_key`), quoted.
   */
  label(key) {
    return key.startsWith("l10n:") ? `"${key.slice(5)}"` : `#${key}`;
  }

  describe(id, entry, data) {
    const shot = data.shots[entry.shot];
    const where = [
      entry.popup ? `in #${entry.popup}` : null,
      entry.doc ? `in ${entry.doc}` : null,
    ].filter(Boolean);
    return `${this.label(id)}${entry.tag ? ` <${entry.tag}>` : ""} ${where.join(" ")} — ${shot.combo.join(", ")}`;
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
    overlay.setAttribute("aria-label", `${this.label(id)} in a screenshot`);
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

  /**
   * An element's key, by its symbol: its id, by its `UI_` symbol, or, for
   * an element without an id, its Fluent id's (`l10n:<id>`), by its message's
   * `FTL_` symbol (ex: markup's `data-l10n-id`).
   */
  idOf(sym) {
    if (sym?.startsWith("UI_")) {
      return sym.slice(3);
    }
    return sym?.startsWith("FTL_") ? `l10n:${sym.slice(4)}` : null;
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
    for (const span of document.querySelectorAll("[data-symbols*='UI_'], [data-symbols*='FTL_']")) {
      const ids = span.dataset.symbols.split(",").map(s => this.idOf(s)).filter(Boolean);
      const id = ids.find(i => data.elements[i]?.length);
      if (!id) {
        continue;
      }
      span.classList.add("ui-shot-has");
      span.addEventListener("mouseenter", () => this.hoverSoon(span, id, data));
      span.addEventListener("mouseleave", () => this.unhoverSoon());
      // (A click opens the context menu, which the crop would cover.)
      span.addEventListener("click", () => this.dismissHover());
    }
  }

  /**
   * Whether the context menu is shown: crops aren't, while it is (ex: when
   * the pointer goes from the menu back over the id it's for).
   */
  menuShown() {
    return !!(window.ContextMenu?.menu && ContextMenu.active);
  }

  hoverSoon(span, id, data) {
    clearTimeout(this.hoverTimer);
    this.hoverTimer = setTimeout(() => {
      if (!this.menuShown()) {
        this.hover(span, id, data);
      }
    }, 350);
  }

  unhoverSoon() {
    clearTimeout(this.hoverTimer);
    this.hoverTimer = setTimeout(() => this.hoverCard?.remove(), 300);
  }

  dismissHover() {
    clearTimeout(this.hoverTimer);
    this.hoverCard?.remove();
    this.hoverCard = null;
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
 * thumbnails, and the one selected, with its elements' boxes, which are their
 * `UI_` symbols, whose clicks show the context menu (see context-menu.js),
 * with the elements' symbols' information (`symbols`, which the view merges
 * into SYM_INFO): their definitions, uses, diagrams (the code they run, what
 * activates them), the tests clicking them, and their screenshots.
 */
class UIView {
  constructor(container, { tree, path, symbols }) {
    this.container = container;
    this.tree = tree;
    this.path = path;
    window.SYM_INFO = Object.assign(window.SYM_INFO || {}, symbols || {});
  }

  /**
   * The document's path, as the page's breadcrumbs (as its source listing's
   * are, which the next search's results take off again; see search.js),
   * with the view switcher's way back to its source (see output.rs's
   * `view_switcher_html`).
   */
  breadcrumbs() {
    const crumbs = document.querySelector(".breadcrumbs");
    if (!crumbs || crumbs.querySelector(".view-switcher")) {
      return;
    }
    const sourceUrl = path => `/${this.tree}/source/${path.split("/").map(encodeURIComponent).join("/")}`;
    const parts = this.path.split("/");
    parts.forEach((name, i) => {
      const separator = document.createElement("span");
      separator.className = "path-separator";
      separator.textContent = "/";
      const link = document.createElement("a");
      link.href = sourceUrl(parts.slice(0, i + 1).join("/"));
      link.textContent = name;
      crumbs.append(separator, link);
    });
    const views = document.createElement("nav");
    views.className = "view-switcher";
    views.setAttribute("aria-label", "Views of this file");
    const source = views.appendChild(document.createElement("a"));
    source.href = sourceUrl(this.path);
    source.title = "The file's source, with its code's links";
    source.textContent = "Source";
    const shots = views.appendChild(document.createElement("a"));
    shots.setAttribute("aria-current", "page");
    shots.title = "Its UI, in screenshots of Firefox, whose elements go to their code";
    shots.textContent = "Screenshots";
    crumbs.append(views);
  }

  async render() {
    this.breadcrumbs();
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
    // (The view's screenshots of each element, as a file's data, for the
    // context menu's "Show #id in a screenshot"; see `entriesFor`.)
    const elements = {};
    for (const [shot, shotElements] of Object.entries(data.elements)) {
      for (const element of shotElements) {
        (elements[this.keyOf(element)] ||= []).push({ shot, rect: element.rect, tag: element.tag, popup: element.popup });
      }
    }
    UIScreenshots.loadedPageData = { meta: data.meta, shots: data.shots, elements };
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
  }

  /** An element's key (see `UIScreenshots.label`). */
  keyOf(element) {
    return element.id || `l10n:${element.l10n}`;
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
      // (A symbol, whose click is the context menu's; see context-menu.js's
      // `tryShowOnClick`.)
      // (An element without an id is its Fluent message's, by its path
      // from its nearest ancestor with an id.)
      box.className = "ui-view-box symbol";
      box.dataset.symbols = element.id ? `UI_${element.id}` : `FTL_${element.l10n}`;
      box.title = element.id
        ? `#${element.id}${element.tag ? ` <${element.tag}>` : ""}`
        : `${element.anchor ? `#${element.anchor} > ` : ""}${element.path} ("${element.l10n}")`;
      box.title += element.popup ? ` in #${element.popup}` : "";
      box.style.left = `${Math.round(x * scale)}px`;
      box.style.top = `${Math.round(y * scale)}px`;
      box.style.width = `${Math.max(4, Math.round(w * scale))}px`;
      box.style.height = `${Math.max(4, Math.round(h * scale))}px`;
    }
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
