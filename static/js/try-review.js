/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

"use strict";

// A try push's review view (the `try-review:` query term's; see the tools'
// try_review.rs): its parts' review marks (see review-state.js), kept in the
// browser and shared with its other tabs, the review's summary in the
// navigation panel (what's marked how, and that it's kept), the view's crumbs
// in the page's breadcrumbs, and its sections and patches hidden when the
// panel's facets hide all of their files (and its definitions, all of their
// hunks), and its patches' buttons hiding their rename-only hunks.

// (A menu's groups in `count` columns of about as many rows.)
function menuColumns(groups, count) {
  const rows = groups.reduce((n, group) => n + group.items.length + 1, 0);
  const perColumn = Math.ceil(rows / count);
  const out = [[]];
  let inColumn = 0;
  for (const group of groups) {
    if (inColumn > 0 && inColumn + group.items.length + 1 > perColumn && out.length < count) {
      out.push([]);
      inColumn = 0;
    }
    out[out.length - 1].push(group);
    inColumn += group.items.length + 1;
  }
  return out;
}

// Fills a menu with its groups in as many columns as fit within `maxWidth`
// (at most 3, and about 16 rows each), or else in one, whose items' text is
// cut short (with their whole text as their titles).  The menu is laid out
// hidden first, and measured, so that it's shown at its size, never
// wrapping its items' icons and text apart nor resizing once it's shown.
function fillFittedMenu(menu, groups, maxWidth) {
  const element = menu.menu;
  const rows = groups.reduce((n, group) => n + group.items.length + 1, 0);
  const most = Math.min(3, Math.max(1, Math.ceil(rows / 16)));
  element.classList.remove("tr-menu-narrow");
  element.style.removeProperty("--tr-menu-width");
  element.style.visibility = "hidden";
  element.style.display = "flex";
  try {
    for (let count = most; count >= 1; count--) {
      fillCrashMenu(menu, menuColumns(groups, count));
      if (element.scrollWidth <= maxWidth || count == 1) {
        break;
      }
    }
    if (element.scrollWidth > maxWidth) {
      element.classList.add("tr-menu-narrow");
      element.style.setProperty("--tr-menu-width", `${Math.max(200, maxWidth)}px`);
      for (const link of element.querySelectorAll("a")) {
        link.title ||= link.textContent.trim();
      }
    }
  } finally {
    element.style.visibility = "";
  }
}

var TryReview = new (class TryReview {
  constructor() {
    this.root = document.getElementById("try-review");
    if (!this.root || typeof TRY_REVIEW == "undefined" || typeof ReviewState == "undefined") {
      return;
    }
    this.review = new ReviewState.Review(TRY_REVIEW.key, TRY_REVIEW.indices);
    for (const [id, parent, level, label] of TRY_REVIEW.parts) {
      this.review.addPart(id, parent, level, label);
    }
    this.moveCrumbs();
    this.addPatchPicker();
    this.addJumpPicker();
    this.addThenNowCrumb();
    this.addPanelSection();
    const facetsChanged = () => {
      // (The facets decide anew, so what going somewhere showed is theirs
      // again; but hunks only moving lines stay hidden if their files' reorder
      // summaries hide them.)
      this.dropReveal();
      this.hideReordering();
      this.hideEmpty();
      this.updateRenameToggles();
      if (!this.revealedHash) {
        this.revealedHash = true;
        this.revealHashTarget();
      }
    };
    this.root.addEventListener("facetschange", facetsChanged);
    this.addRenameToggles();
    this.addRevealing();
    this.addReorders();
    this.addLeftoversFinding();
    // (If the facets applied theirs before this script ran, as facets.js,
    // deferred as this script is, does on a review, whose facet bar comes
    // first, their first "facetschange" came before this listener; so what it
    // does is done now: ex: hiding the definitions all of whose hunks the
    // URL's facets hide (ex: `?-facet-rename=scope`), which a page loaded so
    // showed, as headings without hunks, until the facets changed.)
    if (window.ResultFacets) {
      facetsChanged();
    }
    this.watchSemanticPhase();
    this.addOtherDiffs();
    this.ready = this.start();
  }

  // A try push's review (but a landed stack's) of Phabricator revisions'
  // patches says which of their other diffs the code review bot pushed to try
  // (newest first, by the data API's `phab-try` with `all=1`; see the tools'
  // `code_review::RevisionDiff`), in a collapsed note after its heading and
  // its semantic analysis's notes: each diff's push, linked to its review
  // (which imports it, if it isn't), whether it's imported, and with its
  // semantic analysis, and its patches' inter-diffs to the page's (by their
  // revisions; older on the left).  Ex: a revision whose latest diff's
  // semantic analysis is waiting, whose previous diff's push has its own.
  // (asuth, 2026-12-16: "Can we also have the current review page mention if
  // we indexed previous revisions and potentially provide inter-diff links
  // for any patches?  This could go in a details block.")  As the bot's pushes
  // come and go, it's asked for once the page has loaded, rather than being
  // the page's; it says nothing if it can't be asked (ex: the WAF's browser
  // check answering instead).
  async addOtherDiffs() {
    const tree = TRY_REVIEW.tree;
    // (The review's key is its push's, `{tree}/try/{push}`.)
    const push = TRY_REVIEW.key.startsWith(`${tree}/try/`) ? TRY_REVIEW.key.slice(tree.length + 5) : "";
    if (!/^([0-9a-f]{12,40}|git\/[0-9a-f]{40})$/.test(push)) {
      return;
    }
    // (The page's patches' commits, by their revisions.)
    const ours = new Map();
    for (const patch of this.root.querySelectorAll(".tr-patch[data-phab]")) {
      const rev = patch.querySelector(".tr-patch-rev")?.getAttribute("href")?.split("/").pop();
      const n = Number(patch.dataset.phab);
      if (rev && !ours.has(n)) {
        ours.set(n, { rev, n: patch.id.replace("tr-patch-", "") });
      }
    }
    const revisions = [...ours.keys()].slice(0, 8);
    const answers = await Promise.all(revisions.map(async revision => {
      try {
        const response = await fetch(`/${tree}/api/v1/phab-try?revision=${revision}&all=1`);
        const diffs = response.ok ? await response.json() : null;
        return Array.isArray(diffs) ? [revision, diffs] : null;
      } catch (e) {
        return null;
      }
    }));
    const shown = answers.filter(answer => answer &&
                                           answer[1].some(diff => diff.push != push));
    if (!shown.length) {
      return;
    }
    const when = created => created.slice(0, 16).replace("T", " ") + " UTC";
    const short = name => name.replace(/^git\//, "").slice(0, 12);
    const plural = (n, word) => `${n} ${word}${n == 1 ? "" : "s"}`;
    const status = diff => {
      switch (diff.status?.state) {
        case "notImported": return "not imported; its review imports it";
        case "queued":
        case "running": return "being imported";
        case "analyzing": return "imported, its semantic analysis waiting or running";
        case "imported": return diff.semantic ? "imported, with semantic analysis" : "imported, without semantic analysis";
        default: return "";
      }
    };
    const details = document.createElement("details");
    details.className = "tr-note tr-other-diffs";
    const summary = document.createElement("summary");
    const parts = [];
    let total = 0;
    let analyzed = 0;
    for (const [revision, diffs] of shown) {
      const self = diffs.find(diff => diff.push == push);
      const others = diffs.filter(diff => diff != self);
      total += others.length;
      analyzed += others.filter(diff => diff.semantic).length;
      const section = document.createElement("div");
      const heading = document.createElement("p");
      heading.append(`D${revision}'s ${plural(others.length, "other diff")} pushed to try` +
                     (self ? `, besides this one (${when(self.created)}):` : ":"));
      const list = document.createElement("ul");
      for (const diff of others) {
        const item = document.createElement("li");
        const link = document.createElement("a");
        link.href = diff.review;
        link.textContent = `pushed ${when(diff.created)}`;
        const order = self ? (diff.created < self.created ? "earlier" : "later") : "";
        item.append(link, ` (${short(diff.push)}${order ? `, ${order}` : ""}): ${status(diff)}`);
        // (Its patches' inter-diffs to the page's, by their revisions.)
        const interdiffs = [];
        for (const commit of diff.commits || []) {
          const mine = ours.get(commit.phab);
          if (!mine || mine.rev == commit.rev) {
            continue;
          }
          const [before, after] = order == "later" ? [mine.rev, commit.rev] : [commit.rev, mine.rev];
          const a = document.createElement("a");
          a.href = `/${tree}/interdiff/${before}/${after}`;
          a.className = "tr-other-interdiff";
          a.textContent = `patch ${mine.n} (D${commit.phab})`;
          interdiffs.push(a);
        }
        if (interdiffs.length) {
          item.append(". Inter-diffs: ");
          interdiffs.forEach((a, i) => item.append(...(i ? [", ", a] : [a])));
        }
        item.append(".");
        list.append(item);
      }
      section.append(heading, list);
      parts.push(section);
    }
    summary.textContent = `${plural(total, "other diff")} of ${shown.length == 1 ? `D${shown[0][0]}` : "its revisions"} pushed to try` +
      (analyzed ? ` (${analyzed} with semantic analysis)` : "");
    details.append(summary, ...parts);
    const after = [...this.root.querySelectorAll(".tr-head, .tr-semantic-pending, .tr-semantic-head, .tr-semantic-trunk")]
      .filter(element => !element.closest(".tr-group")).pop();
    if (after) {
      after.after(details);
    } else {
      this.root.prepend(details);
    }
  }

  // While the push's semantic analysis is waiting or running (see the tools'
  // `semantic_pending_note`), its note says so as the web server's import
  // status does (how many are ahead of it, or how long it's run, at which
  // step), which the pipeline-server rendering the page doesn't know; and
  // once it's done, that a reload has it.
  watchSemanticPhase() {
    const note = this.root.querySelector(".tr-semantic-pending[data-status-url]");
    if (!note) {
      return;
    }
    const poll = async () => {
      let status;
      try {
        status = await (await fetch(note.dataset.statusUrl, { cache: "no-store" })).json();
      } catch (e) {
        setTimeout(poll, 5000);
        return;
      }
      if (status.state == "analyzing") {
        const cost = status.tus ? ` of ${status.tus} translation unit${status.tus == 1 ? "" : "s"}` : "";
        const time = status.seconds >= 60 ? `${Math.floor(status.seconds / 60)} min` : `${status.seconds} s`;
        const state = status.seconds !== undefined ? `is running (${time} so far${status.step ? `, at ${status.step}` : ""})`
          : status.ahead > 1 ? `is waiting, after ${status.ahead} others`
          : status.ahead == 1 ? "is waiting, after 1 other"
          : status.ahead == 0 ? "is next"
          : "is waiting";
        note.textContent = `Its semantic analysis${cost} ${state}: its jumps, references and diagrams are here once it's done (reload the page then).`;
        setTimeout(poll, 3000);
      } else if (status.state == "imported") {
        const reload = document.createElement("a");
        reload.href = location.href;
        reload.textContent = "reload the page";
        reload.addEventListener("click", event => {
          event.preventDefault();
          location.reload();
        });
        note.replaceChildren("Its semantic analysis is done: ", reload, " for its jumps, references and diagrams.");
        note.dataset.done = "";
      }
    };
    setTimeout(poll, 1000);
  }

  async start() {
    await this.review.open();
    // (Each part's strip, where the view left a slot for it.)
    for (const slot of this.root.querySelectorAll(".tr-strip[data-part]")) {
      slot.replaceWith(ReviewState.strip(this.review, slot.dataset.part));
    }
    // (And where its state matters more than changing it, ex: a patch's
    // heading, a button of its mark, which opens its strip.)
    for (const slot of this.root.querySelectorAll(".tr-state[data-part]")) {
      slot.replaceWith(ReviewState.stateButton(this.review, slot.dataset.part));
    }
    this.rememberLooking();
    this.addLineNotes();
    this.measureHeads();
    this.addLineHover();
    this.addExpanders();
    this.addContinues();
    this.addAlignToggle();
    ReviewState.bind(this.review, this.root);
    this.drawSlicings();
    this.summaryBox.append(ReviewState.summary(this.review, [
      ["patch", "Patches"],
      ["file", "Files"],
      ["class", "Classes"],
      ["function", "Functions"],
      ["hunk", "Hunks"],
    ], part => this.go(part)));
    this.review.subscribe(() => this.updateStatus());
    this.updateStatus();
    this.focusRevision();
    this.root.dataset.reviewReady = "";
    this.settleScrollRestoration();
  }

  // A reload's (or Back's or Forward's) scroll restoration, which Firefox
  // can keep pending past the page's load, until its old position is
  // reached (which a page laid out differently since, ex: by its facets or
  // its view's columns, needn't be), and then re-apply at the page's next
  // layout change: ex: a leftovers button's results jumped the page pages
  // away (asuth, 2026-12-17: "after having reloaded the page and using that
  // anchor, when I click the button again, my page scrolling offset
  // suddenly jumps upwards by several pages into patch 6"; in the Before &
  // After view, after one reload).  A scroll of the page's own, once it's
  // loaded and ready, ends it, where the page is.
  settleScrollRestoration() {
    const type = performance.getEntriesByType?.("navigation")?.[0]?.type;
    if (type != "reload" && type != "back_forward") {
      return;
    }
    const settle = () => {
      const [x, y] = [window.scrollX, window.scrollY];
      window.scrollTo(x, y > 0 ? y - 1 : y + 1);
      window.scrollTo(x, y);
    };
    if (document.readyState == "complete") {
      settle();
    } else {
      window.addEventListener("load", settle, { once: true });
    }
  }

  // The lines before and after a hunk which the page has (see the tools'
  // `expander_html`): its row asking for them, on either side, shows them on
  // both, the template after each side's row replacing it (whose rows the
  // line hover's index then adds; see `addLineHover`).
  addExpanders() {
    this.root.addEventListener("click", event => {
      const button = event.target.closest(".tr-expand-button");
      const row = button?.closest(".tr-expand");
      const pair = row?.closest(".then-now");
      if (!pair) {
        return;
      }
      for (const side of pair.querySelectorAll(`.tr-expand[data-expand="${row.dataset.expand}"]`)) {
        const template = side.nextElementSibling;
        if (template?.matches("template.tr-more")) {
          side.replaceWith(template.content.cloneNode(true));
          template.remove();
        }
      }
    });
  }

  // The rows linking a hunk and the hunk whose lines are just after its own
  // (see the tools' `continues_html`), at each end, on either side: while
  // one is hovered over or focused, every row of the pair is lit, so that
  // where the code goes on is plain without following the link.  (Rows an
  // expander adds later are found then; see `addExpanders`.)
  addContinues() {
    const light = (event, on) => {
      const row = event.target.closest?.(".tr-continues");
      if (!row || (event.relatedTarget && row.contains(event.relatedTarget))) {
        return;
      }
      const pair = CSS.escape(row.dataset.continues);
      for (const end of this.root.querySelectorAll(`.tr-continues[data-continues="${pair}"]`)) {
        end.classList.toggle("tr-continues-lit", on);
      }
    };
    this.root.addEventListener("mouseover", event => light(event, true));
    this.root.addEventListener("mouseout", event => light(event, false));
    this.root.addEventListener("focusin", event => light(event, true));
    this.root.addEventListener("focusout", event => light(event, false));
  }

  // A Phabricator revision's review URL (`/{tree}/review/phab/D123`, its
  // latest diff's push's review, or `.../D123/{push}`; see the web-server's
  // `review` route) starts at the revision's patch, which the push's stack
  // has below it, unless the URL has a fragment.
  focusRevision() {
    const match = location.pathname.match(/\/review\/phab\/D(\d+)(?:\/[0-9a-f]+)?\/?$/);
    if (!match || location.hash.length > 1) {
      return;
    }
    const patch = this.root.querySelector(`.tr-patch[data-phab="${match[1]}"]`);
    if (patch) {
      this.root.dataset.focusedPatch = patch.id;
      if (patch != this.root.querySelector(".tr-patch")) {
        patch.scrollIntoView({ block: "start" });
      }
    }
  }

  // (The view's trail, after the tree's, in the page's breadcrumbs.)
  moveCrumbs() {
    this.crumbs = this.root.querySelector(".tr-crumbs");
    const breadcrumbs = document.querySelector(".breadcrumbs");
    if (this.crumbs && breadcrumbs) {
      breadcrumbs.append(this.crumbs);
      this.crumbs.hidden = false;
    }
  }

  // The breadcrumbs' patch: the one scrolled to (see `updateCurrentPatch`),
  // with a picker of the patches (see `fillPatchMenu`).
  addPatchPicker() {
    this.patchLink = this.crumbs?.querySelector(".tr-crumb-patch-link");
    this.patchSections = [...this.root.querySelectorAll(".tr-patch")];
    const picker = document.getElementById("tr-patch-picker");
    if (!picker || typeof CrashMenu == "undefined") {
      return;
    }
    this.patchMenu = new CrashMenu(picker, document.getElementById("tr-patch-menu"),
                                   this.crumbs.querySelector(".tr-crumb-patch"),
                                   menu => this.fillPatchMenu(menu));
    const open = this.patchMenu.open.bind(this.patchMenu);
    this.patchMenu.open = () => {
      open();
      this.keepInView(this.patchMenu.menu);
    };
    let scheduled = false;
    window.addEventListener("scroll", () => {
      if (!scheduled) {
        scheduled = true;
        requestAnimationFrame(() => {
          scheduled = false;
          this.updateCurrentPatch();
        });
      }
    }, { passive: true });
    this.updateCurrentPatch();
  }

  // The patch picker's menu: the patches, in order, each with its mark, by
  // their bugs if they're of more than one (each run of patches of one bug,
  // by the first bug number in their summaries; see the tools'
  // `render_review`), as a push of several bugs' stacks has, rather than by
  // the review's groups, as the picker only goes to patches; asuth,
  // 2026-12-16: "since the picker really only provides navigation to
  // specific patches, the groups seem like a waste of space ... The one
  // level of hierarchy that is potentially interesting is when we have
  // multiple bugs referenced for a single landing that contained them all,
  // in which case grouping them by bug makes some sense."
  fillPatchMenu(menu) {
    const patches = TRY_REVIEW.patches;
    const byBug = new Set(patches.map(patch => patch.bug ?? null)).size > 1;
    const item = i => new MenuItem({
      html: `<span class="tr-menu-mark">${this.icon(patches[i].part)}</span> ` +
            `<span class="tr-menu-patch">Patch ${i + 1}: ${escapeHtml(patches[i].summary)}</span>`,
      classNames: byBug ? ["indent"] : [],
      attrs: { "data-patch": String(i) },
      action: () => {
        menu.hide();
        this.showPatch(i);
      },
    });
    const groups = [];
    patches.forEach((patch, i) => {
      const label = byBug ? (patch.bug ? `Bug ${patch.bug}` : "No bug") : null;
      if (!groups.length || groups[groups.length - 1].label != label) {
        groups.push({ label, items: [] });
      }
      groups[groups.length - 1].items.push(item(i));
    });
    fillFittedMenu(menu, groups, this.root.getBoundingClientRect().width - 16);
    return menu.menu.querySelector(`a[data-patch="${this.currentPatch ?? 0}"]`);
  }

  // (A picker's menu within the view, whose right the navigation panel can
  // cover, rather than the window; see `fillFittedMenu`.)
  keepInView(menu) {
    const over = menu.getBoundingClientRect().right - this.root.getBoundingClientRect().right;
    if (over > 0) {
      menu.style.left = Math.max(0, menu.offsetLeft - over) + "px";
    }
  }

  // (A part's mark's icon, as HTML: its own, or what it has from its
  // container.)
  icon(part) {
    return ReviewState.iconHtml(this.review.effective(part).state);
  }

  // The sections' jump picker: a popup, under the section's heading, of its
  // patch's files, classes and functions by section, each with its mark,
  // going to it.  (One menu, which each section's button opens.)
  addJumpPicker() {
    const menu = document.getElementById("tr-jump-menu");
    if (!menu || typeof CrashMenu == "undefined") {
      return;
    }
    const jumps = new CrashMenu(null, menu, null, () => this.fillJumpMenu(jumps));
    // (Its heading above the later ones while it's open, which would
    // otherwise cover it.)
    jumps.hide = () => {
      CrashMenu.prototype.hide.call(jumps);
      menu.parentElement?.classList.remove("tr-jumping");
    };
    this.root.addEventListener("click", event => {
      const button = event.target.closest(".tr-jump-picker");
      if (!button) {
        return;
      }
      const shown = jumps.isShown() && jumps.button == button;
      jumps.hide();
      if (shown) {
        return;
      }
      jumps.button = button;
      jumps.anchor = button;
      const head = button.closest(".tr-section-head");
      head.append(menu);
      head.classList.add("tr-jumping");
      jumps.open();
      this.keepInView(menu);
    });
  }

  fillJumpMenu(jumps) {
    const button = jumps.button;
    const here = button.closest(".tr-section");
    const patch = button.closest(".tr-patch");
    let focus = null;
    const groups = [...patch.querySelectorAll(".tr-section")].filter(section => !section.hidden).map(section => {
      const items = [];
      for (const file of section.querySelectorAll(".tr-file[data-part]")) {
        if (file.hidden) {
          continue;
        }
        const path = file.dataset.path ?? "";
        const slash = path.lastIndexOf("/");
        items.push(this.jumpItem(jumps, file, ["tr-menu-file"],
          `<span class="tr-menu-path">${escapeHtml(path.slice(slash + 1))}</span>` +
          (slash > 0 ? ` <span class="crash-menu-owner">${escapeHtml(path.slice(0, slash + 1))}</span>` : "")));
        for (const def of file.querySelectorAll(".tr-def[data-part]")) {
          // (As its heading says it, under its class, if it's in one.)
          const head = def.querySelector(":scope > .tr-def-head");
          const kind = head?.querySelector(".tr-def-kind")?.textContent ?? "";
          const name = head?.querySelector(".tr-def-name")?.textContent ?? "";
          const nested = def.parentElement.closest(".tr-def") && file.contains(def.parentElement.closest(".tr-def"));
          items.push(this.jumpItem(jumps, def, nested ? ["indent", "tr-menu-deeper"] : ["indent"],
            `<span class="crash-menu-owner">${escapeHtml(kind)}</span> ` +
            `<span class="tr-menu-def">${escapeHtml(name)}</span>`));
        }
      }
      if (section == here) {
        focus = items[0];
      }
      return {
        label: section.querySelector(".tr-section-label")?.textContent ?? "",
        detail: section == here ? "(this section)" : null,
        items,
      };
    });
    fillFittedMenu(jumps, groups, this.root.getBoundingClientRect().width - 16);
    return focus?.getFocusableElement();
  }

  jumpItem(jumps, element, classNames, html) {
    return new MenuItem({
      html: `<span class="tr-menu-mark">${this.icon(element.dataset.part)}</span> ${html}`,
      classNames,
      action: () => {
        jumps.hide();
        this.goTo(element);
      },
    });
  }

  showPatch(i) {
    const section = this.patchSections[i];
    if (!section) {
      return;
    }
    section.hidden = false;
    this.remember(section);
    section.scrollIntoView();
    // (Picked, even if the page can't scroll it under the breadcrumbs.)
    this.setCurrentPatch(i);
  }

  // (The patch whose section is under the breadcrumbs, or the first; or,
  // scrolled to the end, where the last ones can't get under them, the last
  // one whose top is in sight.)
  updateCurrentPatch() {
    if (!this.patchLink || this.patchSections.length == 0) {
      return;
    }
    const top = (document.querySelector(".breadcrumbs")?.getBoundingClientRect().bottom ?? 0) + 4;
    const scroller = document.scrollingElement;
    const atEnd = scroller.scrollTop + scroller.clientHeight >= scroller.scrollHeight - 2 &&
      scroller.scrollTop > 0;
    let current = 0;
    this.patchSections.forEach((section, i) => {
      const sectionTop = section.getBoundingClientRect().top;
      if (!section.hidden && (sectionTop <= top || (atEnd && sectionTop < window.innerHeight))) {
        current = i;
      }
    });
    this.setCurrentPatch(current);
  }

  setCurrentPatch(current) {
    if (current === this.currentPatch) {
      return;
    }
    this.currentPatch = current;
    const summary = TRY_REVIEW.patches[current]?.summary ?? "";
    this.patchLink.textContent = `Patch ${current + 1} of ${this.patchSections.length}`;
    this.patchLink.title = summary;
    this.patchLink.href = `#${this.patchSections[current].id}`;
  }

  // A small copy of the view's Then / Now / Then & Now choice in the
  // breadcrumbs, once the view's own scrolls out of sight.
  addThenNowCrumb() {
    const choice = this.root.querySelector(".tr-head .then-now-modes");
    const crumb = this.crumbs?.querySelector(".tr-crumb-then-now");
    if (!choice || !crumb || typeof IntersectionObserver != "function") {
      return;
    }
    // (Not a "then-now-modes", whose buttons then-now.js handles in their
    // view, which the breadcrumbs aren't in.)
    const copy = choice.cloneNode(true);
    copy.className = "tr-then-now-small";
    crumb.append(copy);
    copy.addEventListener("click", event => {
      const button = event.target.closest("button[data-mode]");
      if (!button) {
        return;
      }
      this.root.dataset.thenNowChosen = "";
      showThenNow(this.root, button.dataset.mode);
    });
    // (Its buttons pressed as the view's are.)
    const sync = () => {
      for (const button of copy.querySelectorAll("button[data-mode]")) {
        button.setAttribute("aria-pressed", String(button.dataset.mode == this.root.dataset.thenNow));
      }
    };
    new MutationObserver(sync).observe(this.root, { attributes: true, attributeFilter: ["data-then-now"] });
    sync();
    new IntersectionObserver(([entry]) => {
      crumb.hidden = entry.isIntersecting;
    }).observe(choice);
  }

  // The groups' dataflow diagrams (see the tools' `group_slicings`): each
  // group's changes' units of the push's slicing, and their neighbors in
  // other groups (dimmed), the ones sharing values or calls linked, laid out
  // by graph-records.js's `drawRecordGraph` (a row's units of the same class
  // in a record of them), each with its part's mark (kept up to date), going
  // to its part when clicked (its source, if it's ctrl-clicked); and with
  // their code, once asked to.
  drawSlicings() {
    const slicing = TRY_REVIEW.slicing;
    this.sliceMarks = [];
    if (!slicing?.groups || typeof drawRecordGraph == "undefined") {
      return;
    }
    for (const figure of this.root.querySelectorAll(".tr-slicing[data-group]")) {
      const data = slicing.groups[Number(figure.dataset.group)];
      if (!data?.nodes.length) {
        continue;
      }
      // (Only its changes which share something with another: those which
      // don't would be a row of unconnected boxes, wider than the window, so
      // they're counted instead.  The tools leave out the figure of a group
      // none of whose changes do; see try_review.rs's `slicing_html`.)
      const linked = new Set(data.edges.flatMap(edge => [edge.from, edge.to]));
      const kept = data.nodes.map((_, i) => i).filter(i => linked.has(i));
      const renumbered = new Map(kept.map((old, i) => [old, i]));
      const nodes = kept.map(i => data.nodes[i]);
      const edges = data.edges.map(edge => ({ ...edge, from: renumbered.get(edge.from), to: renumbered.get(edge.to) }));
      const alone = data.nodes.length - nodes.length;
      if (alone) {
        const note = document.createElement("span");
        note.className = "tr-slicing-alone";
        note.textContent = ` (and ${alone} sharing nothing with the others, not drawn)`;
        figure.querySelector(".tr-slicing-about")?.append(note);
      }
      const canvas = figure.querySelector(".tr-slicing-canvas");
      const draw = withCode => {
        canvas.replaceChildren();
        this.sliceMarks = this.sliceMarks.filter(({ element }) => element.isConnected);
        drawRecordGraph(canvas, nodes, edges, {
          makeNode: node => this.sliceNode(slicing, node, withCode),
          // (Records' cells are too small for their code.)
          scopeOf: node => (withCode ? null : node.scope || null),
          edgeTitle: edge => edge.why.join("; "),
        });
      };
      draw(false);
      const button = figure.querySelector(".tr-slicing-code");
      button?.addEventListener("click", () => {
        const pressed = button.getAttribute("aria-pressed") != "true";
        button.setAttribute("aria-pressed", String(pressed));
        button.textContent = pressed ? "Hide their code" : "Show their code";
        draw(pressed);
      });
    }
    this.review.subscribe(() => {
      for (const { node, mark } of this.sliceMarks) {
        mark.replaceChildren(ReviewState.icon(this.review.effective(node.part).state));
      }
    });
  }

  sliceNode(slicing, node, withCode) {
    const element = document.createElement("a");
    element.className = `crash-graph-node tr-slice-node tr-slice-${node.change}` +
      (node.other != null ? " tr-slice-other" : "");
    // (Its source: the head's, or, all removed, the base's.)
    const removed = node.change == "removed";
    const [base, head] = slicing.query.replace(/^slice-rev:/, "").split("..");
    element.href = `/${TRY_REVIEW.tree}/rev/${removed ? base : head}/` +
      node.path.split("/").map(encodeURIComponent).join("/") +
      (node.lines.length ? `#${node.lines[0]}` : "");
    const file = node.path.split("/").pop();
    const [scope, text] = node.label == node.path ? ["", file] : graphNameLines(node.label);
    if (scope) {
      const line = document.createElement("div");
      line.className = "crash-graph-node-scope";
      line.textContent = scope;
      element.append(line);
    }
    const line = document.createElement("div");
    line.className = "crash-graph-node-text";
    if (node.part) {
      const mark = document.createElement("span");
      mark.className = "tr-slice-mark";
      mark.append(ReviewState.icon(this.review.effective(node.part).state));
      line.append(mark, " ");
      this.sliceMarks.push({ node, mark, element });
    }
    line.append(text);
    element.append(line);
    const lines = node.lines.length > 1
      ? `lines ${node.lines[0]}\u2013${node.lines[node.lines.length - 1]}`
      : node.lines.length ? `line ${node.lines[0]}` : "";
    const where = [
      node.label == node.path ? lines : `${file}${lines ? `, ${lines}` : ""}`,
      node.patch != null ? `patch ${node.patch + 1}` : null,
      node.change == "changed" ? null : node.change,
      node.other != null ? `group ${node.other + 1}` : null,
    ].filter(Boolean).join("; ");
    const sub = document.createElement("div");
    sub.className = "tr-slice-sub";
    sub.textContent = where;
    element.append(sub);
    // (What it removes, up to 8 lines, then its card's lines, what it adds
    // and the lines on their dataflow, by their numbers, with gaps; or, if
    // it has none, what it adds.)
    if (withCode && (node.text.length || node.old_text.length)) {
      const code = document.createElement("pre");
      code.className = "tr-slice-code";
      const add = (text, className, title) => {
        const line = document.createElement("div");
        line.className = className;
        line.textContent = text || " ";
        if (title) {
          line.title = title;
        }
        code.append(line);
      };
      const some = (text, className) => {
        for (const each of text.slice(0, 8)) {
          add(each, className);
        }
        if (text.length > 8) {
          add("\u2026", className);
        }
      };
      some(node.old_text, "tr-removed");
      if (node.card?.length) {
        let last = null;
        for (const line of node.card) {
          if (last !== null && line.line > last + 1) {
            add("\u22ef", "tr-slice-gap");
          }
          last = line.line;
          add(`${String(line.line).padStart(5)}  ${line.text}`,
              line.added ? "tr-added" : "tr-slice-flow", line.why?.join("\n"));
        }
      } else {
        some(node.text, "tr-added");
      }
      element.append(code);
    }
    element.title = `${node.label}\n${node.path}${lines ? `, ${lines}` : ""}` +
      (removed ? " (removed)" : "");
    element.addEventListener("click", event => {
      if (node.part && !event.ctrlKey && !event.metaKey && !event.shiftKey) {
        event.preventDefault();
        this.go(node.part);
      }
    });
    return element;
  }

  // Going somewhere in the review (a picker's, the summary's or a diagram's
  // part, or a patch) is a history entry, so that Back returns to where
  // the page was (the browser keeps each entry's scroll position), and the
  // URL names the part (`#` its element's id), so that Enter in the URL bar
  // scrolls back to it, without reloading.
  remember(element) {
    const target = element.closest("[id]");
    if (target && location.hash != `#${target.id}`) {
      history.pushState(history.state, "", `#${target.id}`);
    }
  }

  // The lines a later patch of the push changes (see the tools'
  // `add_later_changes`), which are marked beside their blame strips, and
  // those their patch moved there, or elsewhere (see the tools'
  // `add_moved_lines`), marked between their numbers and their code: their
  // blame strips' popups say, at their tops (see hyperblame.js's
  // `TokenBlamePopup.lineNotes`), where they moved from (the lines they
  // were, in their hunk), or to (the lines they are), and that later patch's
  // change (the lines its hunk adds), each a link to its hunk (a history
  // entry, so that Back returns to the line).  (Their hunks have them again
  // below them; see the tools' `moved_html` and `later_html`.)
  addLineNotes() {
    // (A patch, by its number and its label; see the tools' `patch_labels`.)
    const patchName = n => {
      const label = TRY_REVIEW.patches?.[n - 1]?.label;
      return label ? `Patch ${n} \u201c${label}\u201d` : `Patch ${n}`;
    };
    const changes = TRY_REVIEW.later || [];
    const moves = TRY_REVIEW.moved || [];
    const movesTo = TRY_REVIEW.moved_to || [];
    if ((!changes.length && !moves.length) || typeof TokenBlamePopup == "undefined") {
      return;
    }
    // (A note of a `kind`, "moved" or "later": its heading, and its lines'
    // code, a link to the hunk whose element is `element`.)
    const note = (kind, headText, lines, empty, element, title) => {
      const head = document.createElement("div");
      head.className = "tr-line-note-head";
      head.textContent = headText;
      const code = document.createElement("a");
      code.className = "tr-line-note-code";
      code.href = `#${element}`;
      code.title = title;
      // (Its lines, a blank one a space, or else what `empty` says.)
      for (const html of lines.length ? lines : [null]) {
        const line = document.createElement("code");
        line.className = "source-line";
        if (html === null) {
          line.textContent = empty;
        } else if (!html) {
          line.textContent = " ";
        } else {
          // (The tools' HTML, of the code's highlighting, escaped there.)
          TrustedHTML.set(line, html);
        }
        code.append(line);
      }
      code.addEventListener("click", event => {
        event.preventDefault();
        BlameStripHoverHandler.keepVisible = false;
        BlamePopup.hide();
        const target = document.getElementById(element);
        if (target) {
          this.goTo(target);
        }
      });
      const section = document.createElement("div");
      section.className = `tr-line-note tr-line-note-${kind}`;
      section.append(head, code);
      return section;
    };
    TokenBlamePopup.lineNotes = row => {
      if (!row.classList.contains("tr-line") || !this.root.contains(row)) {
        return null;
      }
      const notes = [];
      const move = row.dataset.moved !== undefined ? moves[Number(row.dataset.moved)] : null;
      if (move) {
        const lines = move.first == move.last ? `line ${move.first}` : `lines ${move.first}\u2013${move.last}`;
        const where = move.def ? ` (in ${move.def})` : "";
        notes.push(note("moved", `Moved here from ${move.path} ${lines}${where}:`, move.lines, "",
                        move.element, "Go to where it moved from"));
      }
      // (A removed line its patch moved elsewhere, where to; in a later
      // patch's group, which patch moves it, as its move is that patch's,
      // not this one's; see the tools' `later_html`.)
      const to = row.dataset.movedTo !== undefined ? movesTo[Number(row.dataset.movedTo)] : null;
      if (to) {
        const lines = to.first == to.last ? `line ${to.first}` : `lines ${to.first}\u2013${to.last}`;
        const where = to.def ? ` (in ${to.def})` : "";
        const later = row.closest(".tr-later-group[data-patch]");
        const head = later
          ? `${patchName(Number(later.dataset.patch))}${"backout" in later.dataset && !/^back/i.test(TRY_REVIEW.patches?.[Number(later.dataset.patch) - 1]?.label ?? "") ? " (a backout)" : ""} moves it to ${to.path} ${lines}${where}:`
          : `Moved to ${to.path} ${lines}${where}:`;
        notes.push(note("moved", head, to.lines, "", to.element, "Go to where it moved to"));
      }
      const change = row.dataset.later !== undefined ? changes[Number(row.dataset.later)] : null;
      // (One a later patch only removes says so, rather than what it
      // changes to; see the tools' `LaterChange::removed`.)
      if (change?.removed) {
        notes.push(note("later-removed", `${patchName(change.patch + 1)} removes this line.`, [],
                        "(Go to its removal)", change.element,
                        `Go to patch ${change.patch + 1}'s removal`));
      } else if (change) {
        notes.push(note("later", `${patchName(change.patch + 1)} changes this line to:`, change.lines,
                        "(it removes it)", change.element,
                        `Go to patch ${change.patch + 1}'s change`));
      }
      if (!notes.length) {
        return null;
      }
      const box = document.createElement("div");
      box.append(...notes);
      return box;
    };
  }

  // The sticky headings' heights (the patches', the sections' and the
  // files'), each the tallest's, as the next kind's sticks under them (see
  // mozsearch.css's `.try-review`, whose heights are in ems, and least),
  // again when the window's resized (ex: a section's heading wrapping).
  measureHeads() {
    const heads = [
      [".tr-patch-head", "--tr-patch-head-height"],
      [".tr-section-head", "--tr-section-head-height"],
      [".tr-file-head", "--tr-file-head-height"],
      // (Definitions' headings, which stick under their files' and their
      // classes'; the first few, which are all on one line.)
      [".tr-def > .tr-def-head", "--tr-def-head-height"],
    ];
    const measure = () => {
      for (const [, name] of heads) {
        this.root.style.removeProperty(name);
      }
      const heights = heads.map(([selector]) =>
        Math.max(0, ...[...this.root.querySelectorAll(selector)].slice(0, 50).map(head => head.offsetHeight)));
      heads.forEach(([, name], i) => {
        if (heights[i]) {
          this.root.style.setProperty(name, `${heights[i]}px`);
        }
      });
    };
    measure();
    let timer = null;
    window.addEventListener("resize", () => {
      clearTimeout(timer);
      timer = setTimeout(measure, 200);
    });
  }

  // A line's rows (its hunk's, and its others on the page, ex: a moved
  // line's where it moved from; by their `data-line` keys, see the tools'
  // `side_html`) are highlighted together while one of them is hovered over,
  // for following a line between them; and so is its counterpart on the
  // other side of its hunk (a kept line's row there, `data-pair`, or the rows
  // there which have a changed line's words, `data-pair-lines`: where they
  // went, or came from), joined to the line across the gap by a band when the
  // sides are beside each other (see `drawRibbon`; to its block of changed
  // lines there, `data-pair-block`, if none has its words); and the "Moved
  // from" group of a moved line (its move's, `data-moved` and
  // `data-moved-to`, which share the move's index), and the "Changed
  // in"/"Removed in" groups of a line a later patch changes (`data-later`),
  // with its rows there and in the later patch's hunk (its key there,
  // `data-later-line`), and what they became there (the rows with their
  // words in the group); and from those rows, the line they were.  And a
  // "Removed in"/"Changed in" group, hovered over elsewhere than on its rows
  // (ex: its heading, all an "as shown above" one has), lights its hunk's
  // lines it's of (`data-later`) and their counterparts on the other side, as
  // hovering over them does (asuth, 2026-12-16, of bug 1416384's
  // #tr-71c68edb1179, whose patch 8's group comes before patch 10's, though
  // patch 10's lines come before patch 8's: "activate the gray line
  // backgrounds for the affected lines like we do when the lines are
  // directly hovered (and then also the other column's corresponding
  // lines)"); and so does a "Moved from" group, its hunk's moved lines.
  addLineHover() {
    let index = null;
    let laterIndex = null;
    // (The row hovered over, or group, and the rows lit with it.)
    let hovered = null;
    let hoveredGroup = null;
    let shown = [];
    let lit = [];
    let ribbon = null;
    const indexOf = attribute => {
      const map = new Map();
      for (const other of this.root.querySelectorAll(`.tr-line[${attribute}]`)) {
        const key = other.getAttribute(attribute);
        const rows = map.get(key);
        if (rows) {
          rows.push(other);
        } else {
          map.set(key, [other]);
        }
      }
      return map;
    };
    const rowsOf = (key, row) => {
      // (Indexed at the first hover, and again for a row added since.)
      if (!index?.get(key)?.includes(row)) {
        index = indexOf("data-line");
        laterIndex = indexOf("data-later-line");
      }
      return index.get(key) || (row ? [row] : []);
    };
    const light = (element, className) => {
      element.classList.add(className);
      lit.push([element, className]);
    };
    const clear = () => {
      for (const row of shown) {
        row.classList.remove("tr-hover");
      }
      shown = [];
      hovered = null;
      hoveredGroup = null;
      for (const [element, className] of lit) {
        element.classList.remove(className);
      }
      lit = [];
      ribbon?.remove();
      ribbon = null;
    };
    // (A row's counterparts on the other side of its hunk: its kept line's
    // rows there, or the rows with its words.)
    const counterparts = row => {
      const pair = row.closest(".then-now");
      if (!pair) {
        return [];
      }
      if (row.dataset.pair) {
        return rowsOf(row.dataset.pair);
      }
      if (row.dataset.pairBlock) {
        const column = row.closest(".then-code, .now-code");
        const other = [...pair.children].find(child =>
          child !== column && child.matches(".then-code, .now-code"));
        return other ? this.pairRows(row, other, rowsOf) : [];
      }
      return [];
    };
    // (A group's hunk's lines it's of, outside its groups: a later change's,
    // by their `data-later` indices, or a move's, by its index.)
    const groupRows = group => {
      const hunk = group.closest(".tr-hunk");
      if (!hunk) {
        return [];
      }
      const selectors = group.matches(".tr-later-group")
        ? (group.dataset.later ?? "").split(" ").filter(Boolean)
            .map(index => `.tr-line[data-later="${CSS.escape(index)}"]`)
        : group.dataset.movedGroup !== undefined
          ? [`.tr-line[data-moved="${CSS.escape(group.dataset.movedGroup)}"]`]
          : [];
      if (!selectors.length) {
        return [];
      }
      return [...hunk.querySelectorAll(selectors.join(", "))]
        .filter(row => !row.closest(".tr-later-groups, .tr-moved-groups"));
    };
    this.root.addEventListener("mouseover", event => {
      const row = event.target.closest?.(".tr-line[data-line]");
      if (!row) {
        const group = event.target.closest?.(".tr-later-group, .tr-moved-group");
        if (!group) {
          clear();
          return;
        }
        if (group === hoveredGroup) {
          return;
        }
        clear();
        hoveredGroup = group;
        for (const mine of groupRows(group)) {
          for (const other of [...rowsOf(mine.dataset.line, mine), ...counterparts(mine)]) {
            if (!other.classList.contains("tr-hover")) {
              light(other, "tr-hover");
            }
          }
        }
        return;
      }
      // (Its line's other rows light the same, but its counterparts don't:
      // theirs are the rows with their words.)
      if (row === hovered || (hovered && row.dataset.line === hovered.dataset.line)) {
        return;
      }
      clear();
      hovered = row;
      shown = rowsOf(row.dataset.line, row);
      for (const other of shown) {
        other.classList.add("tr-hover");
      }
      // (Its counterpart on the other side.)
      const pair = row.closest(".then-now");
      if (pair && row.dataset.pair) {
        for (const other of rowsOf(row.dataset.pair)) {
          if (!shown.includes(other)) {
            other.classList.add("tr-hover");
            shown.push(other);
          }
        }
      } else if (pair && row.dataset.pairBlock) {
        const column = row.closest(".then-code, .now-code");
        const other = [...pair.children].find(child =>
          child !== column && child.matches(".then-code, .now-code"));
        let theirs = other ? this.pairRows(row, other, rowsOf) : [];
        for (const counterpart of theirs) {
          if (!shown.includes(counterpart)) {
            counterpart.classList.add("tr-hover");
            shown.push(counterpart);
          }
        }
        if (other && !theirs.length) {
          const block = `[data-pair-block="${CSS.escape(row.dataset.pairBlock)}"]`;
          theirs = [...other.querySelectorAll(`.tr-line${block}`)];
        }
        if (other) {
          ribbon = this.drawRibbon(pair, column, [row], other, theirs);
        }
      }
      // (A move's group.)
      for (const mine of ["moved", "movedTo"]) {
        const move = row.dataset[mine];
        if (move === undefined) {
          continue;
        }
        for (const group of this.root.querySelectorAll(`.tr-moved-group[data-moved-group="${CSS.escape(move)}"]`)) {
          light(group, "tr-group-lit");
        }
      }
      // (A later change's group, and the line's rows there and in the later
      // patch's hunk, and what it became there.)
      if (row.dataset.later !== undefined) {
        const hunk = row.closest(".tr-hunk");
        for (const group of hunk?.querySelectorAll(`.tr-later-group[data-later~="${CSS.escape(row.dataset.later)}"]`) ?? []) {
          light(group, "tr-group-lit");
        }
        if (row.dataset.laterLine) {
          for (const other of index.get(row.dataset.laterLine) ?? []) {
            light(other, "tr-hover");
            const group = other.closest(".tr-later-group");
            const column = other.closest(".then-code, .now-code");
            const across = column && [...column.parentElement.children].find(child =>
              child !== column && child.matches(".then-code, .now-code"));
            if (group && hunk?.contains(group) && across) {
              for (const changed of this.pairRows(other, across, rowsOf)) {
                light(changed, "tr-hover");
              }
            }
          }
        }
      }
      // (A later patch's line which a patch before it changed: that line.)
      for (const earlier of laterIndex.get(row.dataset.line) ?? []) {
        light(earlier, "tr-hover");
      }
    });
    this.root.addEventListener("mouseleave", clear);
  }

  // The "Align lines" lens, in the navigation panel's "Lenses" section with
  // the others (see panel.js's `addPageLens`; else, if the user hides that
  // section, a toggle beside the view's Then / Now / Then & Now choice), for
  // the view's "both" mode: while it's on (as it was last left, see
  // `ALIGN_KEY`), each hunk's sides' blocks of changed lines line up, as
  // splinter's do, the shorter side of each block getting a spacer row after
  // it (or where its lines would be, if it has none), as their hunks come
  // near the window (a review can have thousands); and again once the
  // window's resized.  (Kept lines are as tall on both sides, and those an
  // expander adds come on both, so they stay lined up.)
  addAlignToggle() {
    const modes = this.root.querySelector(".tr-head .then-now-modes");
    if (!modes || typeof IntersectionObserver != "function") {
      return;
    }
    // (settings.js's `storageKey`, as review-state.js uses it, where it's loaded.)
    const ALIGN_KEY = typeof storageKey == "function" ? storageKey("try-review-align") : "hb_try-review-align";
    const TITLE = "Line up each hunk's changed lines on both sides, with space where a side has fewer (in the Then & Now view)";
    const choose = on => {
      localStorage.setItem(ALIGN_KEY, on ? "1" : "0");
      apply(on);
    };
    // (Its controls: "off" and "on" buttons, or the one toggle; see
    // `apply`, which presses them.)
    let controls;
    const item = document.createElement("li");
    item.classList.add("lens", "lens-align");
    const label = document.createElement("span");
    label.textContent = "Align lines";
    label.title = TITLE;
    const group = document.createElement("span");
    group.className = "lens-modes";
    group.setAttribute("role", "group");
    group.setAttribute("aria-label", "Align lines");
    controls = [false, true].map(on => {
      const button = document.createElement("button");
      button.type = "button";
      button.textContent = on ? "on" : "off";
      button.dataset.on = String(on);
      button.addEventListener("click", () => choose(on));
      return button;
    });
    group.append(...controls);
    item.append(label, group);
    if (!(typeof Panel != "undefined" && Panel.addPageLens?.(item))) {
      const button = document.createElement("button");
      button.type = "button";
      button.className = "tr-align-toggle";
      button.textContent = "Align lines";
      button.title = TITLE;
      button.addEventListener("click", () => choose(button.getAttribute("aria-pressed") != "true"));
      modes.after(button);
      controls = [button];
    }
    const press = on => {
      for (const control of controls) {
        control.setAttribute("aria-pressed", String(control.dataset.on ? control.dataset.on == String(on) : on));
      }
    };
    // (Only in the "both" mode, whose sides are beside each other.)
    const enable = () => {
      const both = this.root.dataset.thenNow == "both";
      for (const control of controls) {
        control.disabled = !both;
        control.title = both ? TITLE : "Only in the Then & Now view, whose sides are beside each other";
      }
    };
    let alignOn = false;
    let observer = null;
    const clear = () => {
      observer?.disconnect();
      observer = null;
      for (const spacer of this.root.querySelectorAll(".tr-align-spacer")) {
        spacer.remove();
      }
      for (const pair of this.root.querySelectorAll(".then-now[data-aligned]")) {
        delete pair.dataset.aligned;
      }
    };
    const apply = on => {
      alignOn = on;
      press(on);
      enable();
      clear();
      if (!on) {
        return;
      }
      observer = new IntersectionObserver(entries => {
        for (const entry of entries) {
          if (entry.isIntersecting) {
            observer.unobserve(entry.target);
            this.alignPair(entry.target);
          }
        }
      }, { rootMargin: "1000px 0px" });
      for (const pair of this.root.querySelectorAll(".then-now")) {
        observer.observe(pair);
      }
    };
    // (Again, once the view's in its "both" mode, whose sides' rows it
    // measures, and as the window's resized, which can change their heights.)
    const again = () => apply(alignOn);
    new MutationObserver(again).observe(this.root, { attributes: true, attributeFilter: ["data-then-now"] });
    let timer = null;
    window.addEventListener("resize", () => {
      clearTimeout(timer);
      timer = setTimeout(again, 200);
    });
    apply(localStorage.getItem(ALIGN_KEY) == "1");
  }

  // Lines up a hunk's sides' blocks of changed lines (`data-pair-block`; see
  // `addAlignToggle`): measuring every block's rows on both sides first, then
  // giving each block's shorter side a spacer of the difference after its
  // last row (or after its marker of the other side's lines, where its lines
  // would be).  Only while the sides are beside each other.
  alignPair(pair) {
    if (this.root.dataset.thenNow != "both") {
      return;
    }
    const sides = [":scope > .then-code", ":scope > .now-code"].map(selector => pair.querySelector(selector));
    if (sides.some(side => !side)) {
      return;
    }
    for (const spacer of pair.querySelectorAll(".tr-align-spacer")) {
      spacer.remove();
    }
    const blocks = new Set([...pair.querySelectorAll(".tr-line[data-pair-block]")]
      .filter(row => row.closest(".then-now") == pair)
      .map(row => row.dataset.pairBlock));
    const spacers = [];
    for (const block of blocks) {
      const selector = `:scope > .tr-line[data-pair-block="${CSS.escape(block)}"]`;
      const measured = sides.map(side => {
        const rows = [...side.querySelectorAll(selector)];
        const shown = rows.filter(row => !row.classList.contains("tr-other-side"));
        return {
          height: shown.reduce((sum, row) => sum + row.getBoundingClientRect().height, 0),
          after: shown.at(-1) ?? rows.find(row => row.classList.contains("tr-other-side")),
        };
      });
      const difference = measured[0].height - measured[1].height;
      const shorter = difference > 0 ? measured[1] : measured[0];
      if (Math.abs(difference) >= 1 && shorter.after) {
        spacers.push([shorter.after, Math.abs(difference)]);
      }
    }
    for (const [after, height] of spacers) {
      const spacer = document.createElement("div");
      spacer.className = "tr-align-spacer";
      spacer.setAttribute("aria-hidden", "true");
      spacer.style.height = `${height}px`;
      after.after(spacer);
    }
    pair.dataset.aligned = "";
  }

  // A changed line's rows in `other`, the other side of its hunk, which have
  // its words (its `data-pair-lines` keys' rows; see the tools'
  // `HunkLine::pair_lines`), by `rowsOf` (`addLineHover`'s).
  pairRows(row, other, rowsOf) {
    const rows = [];
    for (const key of row.dataset.pairLines?.split(" ") ?? []) {
      for (const counterpart of rowsOf(key)) {
        if (other.contains(counterpart) && !rows.includes(counterpart)) {
          rows.push(counterpart);
        }
      }
    }
    return rows;
  }

  // A band across the gap between a hunk's sides (`pair`, whose sides are
  // beside each other only in the view's "both" mode), from a changed line's
  // row on its side (`column`'s `own` rows) to its rows on the other side
  // (`other`'s `theirs`: those with its words, else its block of changed
  // lines there, or only that block's marker of the lines this side has,
  // hidden in that mode, where the band narrows to where its lines would
  // be), light gray as their highlight is; or null.
  drawRibbon(pair, column, own, other, theirs) {
    const box = pair.getBoundingClientRect();
    const mine = column.getBoundingClientRect();
    const across = other.getBoundingClientRect();
    if (!mine.width || !across.width || !own.length) {
      return null;
    }
    const extent = rows => {
      const rects = rows.map(row => row.getBoundingClientRect()).filter(rect => rect.height);
      if (rects.length) {
        return [Math.min(...rects.map(rect => rect.top)), Math.max(...rects.map(rect => rect.bottom))];
      }
      // (Where the hidden marker is: below the row before it, else above
      // the row after it.)
      const marker = rows[0];
      for (let sibling = marker?.previousElementSibling; sibling; sibling = sibling.previousElementSibling) {
        const rect = sibling.getBoundingClientRect();
        if (rect.height) {
          return [rect.bottom, rect.bottom];
        }
      }
      for (let sibling = marker?.nextElementSibling; sibling; sibling = sibling.nextElementSibling) {
        const rect = sibling.getBoundingClientRect();
        if (rect.height) {
          return [rect.top, rect.top];
        }
      }
      return null;
    };
    const ours = extent(own);
    const yours = extent(theirs);
    if (!ours || !yours) {
      return null;
    }
    // (Left to right, whichever side was hovered.)
    const leftFirst = mine.left < across.left;
    const [left, right] = leftFirst ? [mine, across] : [across, mine];
    const [l, r] = leftFirst ? [ours, yours] : [yours, ours];
    const x1 = left.right - box.left;
    const x2 = right.left - box.left;
    const y = value => value - box.top;
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    svg.setAttribute("class", "tr-ribbon");
    svg.setAttribute("aria-hidden", "true");
    const polygon = document.createElementNS("http://www.w3.org/2000/svg", "polygon");
    polygon.setAttribute("points", [
      [x1, y(l[0])], [x2, y(r[0])], [x2, y(r[1])], [x1, y(l[1])],
    ].map(point => point.join(",")).join(" "));
    svg.append(polygon);
    pair.append(svg);
    return svg;
  }

  // (Marking a part as being looked at is a history entry too, of its
  // element.)
  rememberLooking() {
    this.root.addEventListener("click", event => {
      const button = event.target.closest('.review-mark[data-state="looking"]');
      const box = button?.closest(".review-strip[data-part]");
      if (!box || this.review.own(box.dataset.part) == "looking") {
        return;
      }
      // (The part's element, not the strip's popup's.)
      const part = box.dataset.part;
      const element = [...this.root.querySelectorAll("[data-part][id]")]
        .find(each => each.dataset.part == part && each.contains(box)) ??
        box.closest("[id]");
      if (element) {
        this.remember(element);
      }
    }, true);
  }

  // The navigation panel's section of the review: its status (how many
  // parts are marked, that they're kept, or why not, and undo) and summary
  // (see `ReviewState.summary`), before the panel's "Debug" section.
  addPanelSection() {
    const content = document.getElementById("panel-content") || this.root.querySelector(".tr-head");
    const section = document.createElement("section");
    section.id = "tr-review-pane";
    const title = document.createElement("h4");
    title.textContent = "Your review";
    section.append(title);
    const box = document.createElement("p");
    box.className = "tr-status";
    this.statusText = document.createElement("span");
    this.statusText.className = "tr-status-text";
    this.undoButton = document.createElement("button");
    this.undoButton.type = "button";
    this.undoButton.className = "tr-undo";
    this.undoButton.textContent = "Undo";
    this.undoButton.title = "Undo your latest change to the marks or notes (Ctrl+Z)";
    this.undoButton.disabled = true;
    this.undoButton.addEventListener("click", () => this.review.undo());
    box.append(this.statusText, " ", this.undoButton);
    section.append(box);
    this.summaryBox = document.createElement("div");
    section.append(this.summaryBox);
    const debug = [...content.querySelectorAll(":scope > h4")].find(h4 => h4.textContent == "Debug");
    if (debug) {
      content.insertBefore(section, debug);
    } else {
      content.append(section);
    }
  }

  // Goes to a part (from the summary's lists): scrolls to it, and flashes
  // it, or says the facets hide it.
  go(part) {
    const element = [...this.root.querySelectorAll(
      ".tr-patch[data-part], .tr-file[data-part], .tr-def[data-part], .tr-hunk[data-part]")]
      .find(e => e.dataset.part == part);
    if (element) {
      this.goTo(element);
    }
  }

  goTo(element) {
    this.reveal(element);
    this.remember(element);
    element.scrollIntoView({ block: "start" });
    element.classList.remove("tr-flash");
    void element.offsetWidth;
    element.classList.add("tr-flash");
  }

  updateStatus() {
    const marks = Object.keys(this.review.data.marks).length;
    const notes = Object.keys(this.review.data.notes).length;
    const what = [
      `${marks} mark${marks == 1 ? "" : "s"}`,
      notes ? `${notes} note${notes == 1 ? "" : "s"}` : null,
    ].filter(Boolean).join(" and ");
    this.statusText.textContent = !this.review.persistent || this.review.error
      ? `${what}, not kept: this browser's storage (IndexedDB) isn't available here.`
      : this.review.pending > 0
        ? `${what}, saving\u2026`
        : `${what}, kept in this browser.`;
    this.undoButton.disabled = !this.review.canUndo();
  }

  // A renamed name's leftovers' button listing those a review didn't find
  // (see the tools' `leftovers_html`), if they're few (beside its link to the
  // `leftovers:` query listing them all as search results): it asks the data
  // API for all of them (its `rename-leftovers` route with the name, which
  // greps the revision), on request, and lists those it didn't list, linked
  // as its others are.
  addLeftoversFinding() {
    this.root.addEventListener("click", async event => {
      const button = event.target.closest(".tr-leftovers-find");
      if (!button || button.disabled) {
        return;
      }
      const container = button.closest(".tr-leftovers");
      // (Where the list is, kept as the button changes and what was found
      // comes in after it, whatever else those layout changes would move:
      // ex: a pending scroll restoration; see `settleScrollRestoration`.)
      const keepPlace = () => {
        const top = container?.getBoundingClientRect().top;
        return () => {
          const moved = (container?.getBoundingClientRect().top ?? top) - top;
          if (Math.abs(moved) >= 1) {
            window.scrollBy(0, moved);
          }
        };
      };
      let kept = keepPlace();
      button.disabled = true;
      button.textContent = "Finding them\u2026";
      kept();
      const known = new Set(JSON.parse(button.dataset.known || "[]"));
      const found = document.createElement("span");
      found.className = "tr-leftovers-found";
      try {
        const response = await fetch(button.dataset.url);
        if (!response.ok) {
          throw new Error(`${response.status}`);
        }
        const entries = await response.json();
        kept = keepPlace();
        const leftovers = (entries.find(([name]) => name == button.dataset.name) || [])[1];
        const places = (leftovers?.places || []).filter(place => !known.has(`${place.path}:${place.line || 0}`));
        found.append(places.length ? "Found elsewhere: " : "None found elsewhere.");
        places.forEach((place, i) => {
          if (i) {
            found.append("; ");
          }
          const link = document.createElement("a");
          const name = place.path.split("/").pop();
          link.href = button.dataset.source +
            place.path.split("/").map(encodeURIComponent).join("/") + (place.line ? `#${place.line}` : "");
          link.title = place.path;
          link.textContent = place.line ? `${name}:${place.line}` : name;
          found.append(link, ` (${place.kind}`);
          if (place.symbol) {
            const code = document.createElement("code");
            code.textContent = place.symbol;
            found.append(" in ", code);
          }
          found.append(place.count > 1 ? `, ${place.count} instances)` : ")");
        });
        if (places.length) {
          found.append(".");
        }
        if (leftovers && leftovers.found < leftovers.count) {
          found.append(` And ${leftovers.count - leftovers.found} still not found.`);
        }
        button.remove();
      } catch (e) {
        kept = keepPlace();
        found.append(`Couldn't find them (${e.message}).`);
        button.disabled = false;
        button.textContent = "List them here";
      }
      container?.append(" ", found);
      kept();
    });
  }

  // A file's outline's reorder summary (see the tools' `reorder_html`): its
  // definitions as they were and as they are, side by side, linked by lines
  // between their places (the moved ones' marked), drawn when it's opened
  // and as the page's width changes; and its checkbox hiding the file's hunks
  // which only move lines within it.
  addReorders() {
    const summaries = [...this.root.querySelectorAll("details.tr-reorder")];
    if (!summaries.length) {
      return;
    }
    for (const details of summaries) {
      details.addEventListener("toggle", () => {
        if (details.open) {
          this.drawReorderLinks(details);
        }
      });
    }
    const resize = new ResizeObserver(() => {
      for (const details of summaries) {
        if (details.open) {
          this.drawReorderLinks(details);
        }
      }
    });
    resize.observe(this.root);
    this.root.addEventListener("change", event => {
      if (event.target.closest(".tr-reorder-hide")) {
        this.hideReordering();
        this.hideEmpty();
      }
    });
  }

  drawReorderLinks(details) {
    const svg = details.querySelector(".tr-reorder-links");
    const [was, is] = details.querySelectorAll(".tr-reorder-col");
    if (!svg || !was || !is) {
      return;
    }
    const box = svg.getBoundingClientRect();
    const width = box.width;
    const height = Math.max(was.offsetHeight, is.offsetHeight);
    svg.setAttribute("viewBox", `0 0 ${width} ${height}`);
    svg.setAttribute("height", height);
    const ns = "http://www.w3.org/2000/svg";
    const paths = [];
    const middle = item => {
      const rect = item.getBoundingClientRect();
      return rect.top + rect.height / 2 - box.top;
    };
    for (const left of was.querySelectorAll("[data-place]")) {
      const right = is.querySelector(`[data-place="${left.dataset.place}"]`);
      if (!right) {
        continue;
      }
      const [y1, y2] = [middle(left), middle(right)];
      const path = document.createElementNS(ns, "path");
      path.setAttribute("d", `M 0 ${y1} C ${width / 2} ${y1}, ${width / 2} ${y2}, ${width} ${y2}`);
      path.setAttribute("class", left.classList.contains("tr-reorder-moved")
        ? "tr-reorder-link tr-reorder-link-moved" : "tr-reorder-link");
      paths.push(path);
    }
    svg.replaceChildren(...paths);
  }

  // (The hunks only moving lines within their files, of the files whose
  // reorder summaries' checkboxes hide them; see the tools'
  // `hunk_only_reorders`.)
  hideReordering() {
    for (const box of this.root.querySelectorAll(".tr-reorder-hide")) {
      for (const file of this.root.querySelectorAll(`.tr-file[data-part="${CSS.escape(box.dataset.file)}"]`)) {
        for (const hunk of file.querySelectorAll(".tr-hunk[data-reordered]")) {
          if (box.checked) {
            hunk.hidden = true;
            hunk.dataset.reorderHidden = "";
          } else if (hunk.dataset.reorderHidden !== undefined) {
            delete hunk.dataset.reorderHidden;
            hunk.hidden = false;
          }
        }
      }
    }
  }

  // Going to a part which the navigation panel's facets hide (a hunk, or a
  // definition, file or patch all of whose hunks they hide), from the URL's
  // fragment, a link to it (ex: a "continues" link, or a later change's), or
  // the pickers, shows it anyway (and what it's in, but not their other
  // hidden parts), with a note before it saying so: one note, moved to the
  // part shown, as the blame popup is.  It's hidden again when the page goes
  // somewhere else, or the facets change.  (asuth, 2026-12-15: "the anchored
  // hunk is always displayed even if other state says it shouldn't be ...
  // Arguably the extra info box/prose is useful to help make it clear what's
  // going on although I wouldn't want us to litter the page with boxes like
  // that".)
  addRevealing() {
    this.revealed = [];
    // (In-page links, which needn't change the fragment, ex: to the part
    // it already names.)
    document.addEventListener("click", event => {
      const link = event.target.closest('a[href^="#"]');
      if (!link || event.defaultPrevented || event.button != 0 ||
          event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) {
        return;
      }
      const target = this.fragmentTarget(link.getAttribute("href"));
      if (target && this.reveal(target)) {
        event.preventDefault();
        this.remember(target);
        target.scrollIntoView({ block: "start" });
      }
    });
    window.addEventListener("hashchange", () => this.revealHashTarget());
    // (The URL's fragment's part is shown once the facets have applied
    // theirs: on their first "facetschange", or as this script starts if
    // they had; see the constructor.)
  }

  // The element a fragment (ex: "#tr-71c68edb1179") names in the review.
  fragmentTarget(hash) {
    if (!hash || hash.length < 2) {
      return null;
    }
    let id = hash.slice(1);
    try {
      id = decodeURIComponent(id);
    } catch (e) {}
    const target = document.getElementById(id);
    return target && this.root.contains(target) ? target : null;
  }

  revealHashTarget() {
    const target = this.fragmentTarget(location.hash);
    if (!target) {
      this.dropReveal(true);
      return;
    }
    if (this.reveal(target)) {
      target.scrollIntoView({ block: "start" });
    }
  }

  // Shows a part and what it's in, if the facets hide any of them, with the
  // note before it, and returns whether it did; and hides again what it
  // showed for another part, unless that part is in it.
  reveal(target) {
    if (this.revealed.some(element => element.contains(target))) {
      return false;
    }
    this.dropReveal(true);
    const shown = [];
    for (let element = target; element && element != this.root; element = element.parentElement) {
      if (element.hidden) {
        element.hidden = false;
        shown.push(element);
      }
    }
    if (!shown.length) {
      return false;
    }
    this.revealed = shown;
    const part = target.closest(".tr-hunk, .tr-def, .tr-file, .tr-patch") || target;
    const what = part.classList.contains("tr-hunk") ? "hunk"
      : part.classList.contains("tr-def") ? "definition"
      : part.classList.contains("tr-file") ? "file's change"
      : "patch";
    // (Why: its renames, if the Rename-only hunks facet hides it, all of
    // them being left out, or what they're in.)
    let renames = false;
    try {
      const pairs = (JSON.parse(part.dataset.facets || "{}").rename || [])
        .filter(value => value.includes("/"));
      renames = !!window.ResultFacets && pairs.length > 0 &&
        pairs.every(value => this.renameHidden(value));
    } catch (e) {}
    if (!this.revealNote) {
      this.revealNote = document.createElement("div");
      this.revealNote.className = "tr-reveal-note";
      this.revealNote.setAttribute("role", "note");
      this.revealNoteText = document.createElement("span");
      const hide = document.createElement("button");
      hide.type = "button";
      hide.textContent = "Hide it again";
      hide.addEventListener("click", () => this.dropReveal(true));
      this.revealNote.append(this.revealNoteText, " ", hide);
    }
    this.revealNoteText.textContent = renames
      ? `This ${what} only renames, which the navigation panel's Rename-only hunks filter hides, but it's shown as you went to it.`
      : `The navigation panel's filters hide this ${what}, but it's shown as you went to it.`;
    part.before(this.revealNote);
    return true;
  }

  // Hides again what going somewhere showed (if `restore`; the facets'
  // own changes decide it themselves), and removes the note.
  dropReveal(restore = false) {
    if (restore) {
      for (const element of this.revealed || []) {
        element.hidden = true;
      }
    }
    this.revealed = [];
    this.revealNote?.remove();
  }

  // A patch's button hiding its rename-only hunks (see the tools'
  // `renames_only_html`): it leaves out their renames' values of the
  // Rename-only hunks facet (see `view_facets`), or a kind of renames' value
  // if they're all of its renames (ex: "Classes and namespaces"), as a
  // shift-click of it does; or shows them again, if they're all left out
  // (or values they're in are), keeping the kind's others left out.
  addRenameToggles() {
    this.root.addEventListener("click", event => {
      const button = event.target.closest(".tr-renames-toggle");
      if (!button || !window.ResultFacets) {
        return;
      }
      const values = JSON.parse(button.dataset.renames);
      const all = [...document.querySelectorAll('.facet[data-facet="rename"] .facet-value')]
        .map(value => value.dataset.value);
      const kindOf = value => value.split("/")[0];
      const kinds = new Set(values.map(kindOf));
      const facets = window.ResultFacets;
      if (!values.every(value => this.renameHidden(value))) {
        for (const kind of kinds) {
          const theirs = all.filter(value => value.startsWith(`${kind}/`));
          const mine = values.filter(value => kindOf(value) == kind);
          if (theirs.length && theirs.every(value => mine.includes(value))) {
            for (const value of theirs) {
              facets.setExcluded("rename", value, false);
            }
            facets.setExcluded("rename", kind, true);
          } else {
            for (const value of mine) {
              facets.setExcluded("rename", value, true);
            }
          }
        }
        return;
      }
      for (const kind of kinds) {
        if (facets.isExcluded("rename", kind)) {
          facets.setExcluded("rename", kind, false);
          for (const other of all) {
            if (other.startsWith(`${kind}/`) && !values.includes(other)) {
              facets.setExcluded("rename", other, true);
            }
          }
        }
      }
      for (const value of values) {
        facets.setExcluded("rename", value, false);
      }
    });
    this.updateRenameToggles();
  }

  // Whether a Rename-only hunks facet's value is left out, or a value it's in.
  renameHidden(value) {
    const parts = value.split("/");
    return parts.some((_, i) => ResultFacets.isExcluded("rename", parts.slice(0, i + 1).join("/")));
  }

  updateRenameToggles() {
    if (!window.ResultFacets) {
      return;
    }
    for (const button of this.root.querySelectorAll(".tr-renames-toggle")) {
      const hidden = JSON.parse(button.dataset.renames).every(value => this.renameHidden(value));
      button.hidden = false;
      // (Which say which other patches' hunks they hide too; see the tools'
      // `renames_only_html`.)
      button.textContent = hidden ? (button.dataset.show || "Show these hunks")
        : (button.dataset.hide || "Hide these hunks");
      button.setAttribute("aria-pressed", hidden ? "true" : "false");
    }
  }

  // (A section, or patch, all of whose files the facets hide, is hidden; and
  // a definition, all of whose hunks they hide, ex: its rename-only hunks.)
  hideEmpty() {
    for (const def of this.root.querySelectorAll(".tr-def")) {
      def.hidden = !!def.querySelector(".tr-hunk") && !def.querySelector(".tr-hunk:not([hidden])");
    }
    // (And a file all of whose hunks are hidden, ex: by its reorder summary;
    // the facets hide a file's hunks with it.)
    for (const file of this.root.querySelectorAll(".tr-file[data-hide-empty]")) {
      if (file.querySelector(".tr-hunk")) {
        file.hidden = !file.querySelector(".tr-hunk:not([hidden])");
      }
    }
    for (const section of this.root.querySelectorAll(".tr-section")) {
      section.hidden = !section.querySelector(".tr-file:not([hidden])");
    }
    for (const patch of this.root.querySelectorAll(".tr-patch")) {
      const sections = patch.querySelectorAll(".tr-section");
      patch.hidden = sections.length > 0 && ![...sections].some(section => !section.hidden);
    }
  }
})();
