/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

"use strict";

/**
 * Inlay hints (see tools/src/inlay_hints.rs): the types and parameters' names
 * which the code doesn't spell out, ex: an `auto` variable's type, or the
 * parameter a `true` is passed as, which the navigation panel's "Hints" lens
 * (see panel.js's `createHintsLens`) shows at its mode's level: "some" (1),
 * "more" (2), or "all" (3, with types in full).  A listing's `#file` has their
 * data's URL (`data-inlay-hints`), loaded the first time the lens is on.
 *
 * Each hint is an empty span, whose text is CSS's (`::before`), so that it
 * isn't the line's text (for selections, copies, and other scripts' columns),
 * and whose type's symbol, if it has one, gets the context menu of the type's
 * tokens (with the data the page's SYM_INFO may not have, from the hints'
 * data).
 */
const InlayHints = new (class InlayHints {
  LEVELS = { off: 0, some: 1, more: 2, all: 3 };

  constructor() {
    this.loading = null;
  }

  /** The URL of the page's hints, if it has them. */
  get url() {
    return document.getElementById("file")?.dataset.inlayHints || null;
  }

  /** Show the hints of `mode` (see `LEVELS`), loading them if they aren't. */
  apply(mode) {
    const level = this.LEVELS[mode] ?? 0;
    const root = document.documentElement;
    for (let l = 1; l <= 3; l++) {
      root.classList.toggle(`inlay-hints-${l}`, l === level);
    }
    if (level > 0) {
      this.load();
    }
  }

  load() {
    if (!this.loading && this.url) {
      this.loading = fetch(this.url)
        .then(response => (response.ok ? response.json() : null))
        .then(data => this.insert(data))
        .catch(e => console.warn("Inlay hints failed to load:", e));
    }
    return this.loading;
  }

  insert(data) {
    if (data?.version !== 1) {
      return;
    }
    if (typeof SYM_INFO !== "undefined") {
      for (const [sym, info] of Object.entries(data.syms ?? {})) {
        SYM_INFO[sym] ??= info;
      }
    }
    const byLine = new Map();
    for (const hint of data.hints) {
      let hints = byLine.get(hint.l);
      if (!hints) {
        hints = [];
        byLine.set(hint.l, hints);
      }
      hints.push(hint);
    }
    for (const [line, hints] of byLine) {
      const code = document.querySelector(`#line-${line} > code.source-line`);
      if (!code) {
        continue;
      }
      // (From the line's end, so that splitting its text doesn't move the
      // positions still to come.)
      hints.sort((a, b) => b.c - a.c);
      for (const hint of hints) {
        this.insertAt(code, hint.c, this.createHint(hint));
      }
    }
  }

  createHint(hint) {
    const span = document.createElement("span");
    span.className = `inlay-hint inlay-hint-${hint.k}`;
    span.dataset.v = hint.v;
    span.dataset.t = hint.t;
    if (hint.f) {
      span.dataset.f = hint.f;
    }
    if (hint.s) {
      span.dataset.symbols = hint.s;
    }
    span.title = hint.k === "type" ? `Type: ${hint.f ?? hint.t}` : `Parameter: ${hint.t}`;
    // (Screen readers read the code as it is.)
    span.setAttribute("aria-hidden", "true");
    return span;
  }

  /**
   * Insert `node` at the UTF-16 column `column` of the line `code`, outside
   * the tokens which end or start there (so that a type's hint after a name
   * isn't part of its token's span, nor a parameter's before an argument).
   */
  insertAt(code, column, node) {
    const walker = document.createTreeWalker(code, NodeFilter.SHOW_TEXT);
    const texts = [];
    for (let text = walker.nextNode(); text; text = walker.nextNode()) {
      texts.push(text);
    }
    // The text node which has the column (its start, at a boundary between
    // two), or the last one, if the column is the line's end.
    let offset = 0;
    let text = null;
    let at = 0;
    for (const [i, candidate] of texts.entries()) {
      const length = candidate.data.length;
      if (column < offset + length || i === texts.length - 1) {
        text = candidate;
        at = Math.min(column - offset, length);
        break;
      }
      offset += length;
    }
    if (!text) {
      code.append(node);
      return;
    }
    if (at > 0 && at < text.data.length) {
      text.parentNode.insertBefore(node, text.splitText(at));
      return;
    }
    // At a text node's start (or the line's end): beside the outermost
    // element which the text starts (or ends).
    let target = text;
    if (at === 0) {
      while (target.parentNode !== code && target.parentNode.firstChild === target) {
        target = target.parentNode;
      }
      target.parentNode.insertBefore(node, target);
    } else {
      while (target.parentNode !== code && target.parentNode.lastChild === target) {
        target = target.parentNode;
      }
      target.parentNode.insertBefore(node, target.nextSibling);
    }
  }
})();

// As the setting says (the script is after the listing).
if (InlayHints.url && typeof Settings !== "undefined") {
  InlayHints.apply(Settings.inlayHints.mode);
}
