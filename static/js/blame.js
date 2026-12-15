/**
 * The BlamePopup is used for showing coverage and "annotate" (the less
 * judgemental term for "blame").  It previously was "annotate" specific.  Out
 * of an abundance of laziness and to minimize diff size, the existing
 * terminology is being left intact for now.
 */
var BlamePopup = new (class BlamePopup {
  constructor() {
    this.popup = document.createElement("div");
    this.popup.id = "blame-popup";
    this.popup.className = "blame-popup";
    this.popup.style.display = "none";
    document.body.appendChild(this.popup);

    // The .cov-strip, .blame-strip, macro or gc button for which the popup is currently being displayed.
    this._triggerElement = null;
    this._expansionIndex = null;

    // The previous blame element for which we have already shown the popup.
    //
    // This is the current owner of the popup element.
    this.popupOwner = null;

    // A very simply MRU cache of size 1.  We don't issue an XHR if we already
    // have the data.  This is important for the case where the user is moving
    // their mouse along the same contiguous run of blame data.  In that case,
    // the `triggerElement` changes, but the `revs` stays the same.
    this.prevRevs = null;
    this.prevJson = null;

    // Commit info by rev for the token-centric blame, whose lines can each
    // involve several commits.
    this.commitInfos = new Map();

    this.coverageDetailsShown = true;
    this.hideCoverageStripDetails();
  }

  showCoverageStripDetails() {
    if (this.coverageDetailsShown) {
      return;
    }
    this.coverageDetailsShown = true;
    document.documentElement.classList.add("coverage-details-shown");
  }

  hideCoverageStripDetails() {
    if (!this.coverageDetailsShown) {
      return;
    }
    this.coverageDetailsShown = false;
    document.documentElement.classList.remove("coverage-details-shown");
  }

  detachFromCurrentOwner() {
    if (!this.popupOwner) {
      return;
    }
    this.popupOwner.parentNode.removeAttribute("aria-owns");
    this.popupOwner.setAttribute("aria-expanded", "false");
    this.popupOwner = null;
  }

  // Hides the popup if open.
  hide() {
    this.detachFromCurrentOwner();
    this.popup.style.display = "none";

    this.hideCoverageStripDetails();
  }

  // Asynchronously initiates lookup and display of the blame data for the current
  // `triggerElement`. The popup is added as a child of the blameElt in the DOM.
  async update() {
    // If there's no current element, just bail.
    if (!this.triggerElement) {
      this.hide();
      return;
    }

    // Latch the current element in case by the time our fetch comes back it's
    // no longer the current one.
    const elt = this.triggerElement;
    let content;

    let top;
    let left;

    let isGC = false;
    let gcInfo = null;
    if (Settings.semanticInfo.enabled) {
      if (elt?.dataset?.symbols) {
        for (const sym of elt.dataset.symbols.split(",")) {
          if (sym in SYM_INFO) {
            const info = SYM_INFO[sym];
            if (info.meta && "canGC" in info.meta) {
              gcInfo = info;
              isGC = true;
            }
          }
        }
      }
    }

    const isExpansion = typeof elt.dataset.expansions !== 'undefined' && elt.dataset.expansions !== null;
    const isAnnotate = !!elt.dataset.blame || elt.dataset.hyperblame !== undefined;
    if (isExpansion) {
      content = await this.generateExpansionContent(elt);
      let rect = elt.getBoundingClientRect();
      top = rect.bottom + window.scrollY;
      left = rect.left + window.scrollX;
    } else if (isGC) {
      if (gcInfo.meta.canGC) {
        content = "This function can GC in the following path.<code>";
        content += TrustedHTML.escape(gcInfo.meta.gcPath.split("\n").map(x => "> " + x).join("\n"));
        content += "</code>";
      } else {
        content = "This function cannot GC.";
      }
      let rect = elt.getBoundingClientRect();
      top = rect.bottom + window.scrollY;
      left = rect.left + window.scrollX;
    } else {
      // The coverage and annotate strips are adjacent and it would be bad UX for
      // hovering over the coverage strip to occlude the annotate strip, so we
      // adjust the coverage elements to use the annotate element for positioning.
      let hoverRightOfElt;

      if (elt.dataset.hyperblame !== undefined && await TokenBlamePopup.render(this.popup, elt)) {
        // TokenBlamePopup renders and positions the popup itself.
        if (this.triggerElement == elt) {
          this.detachFromCurrentOwner();
          this.popupOwner = elt;
          elt.parentNode.setAttribute("aria-owns", "blame-popup");
          elt.setAttribute("aria-expanded", "true");
          this.hideCoverageStripDetails();
        }
        return;
      }

      if (isAnnotate) {
        content = await this.generateAnnotateContent(elt);
        hoverRightOfElt = elt;
      } else {
        content = await this.generateCoverageContent(elt);
        // This obviously assumes the known hard-coded DOM from `format.rs`.
        hoverRightOfElt = elt.parentElement.nextElementSibling?.firstElementChild;
      }

      if (!hoverRightOfElt) {
        return;
      }

      let rect = hoverRightOfElt.getBoundingClientRect();
      top = rect.top + window.scrollY;
      left = rect.right + window.scrollX;
    }

    // If no content was returned or the trigger element has changed, bail.
    if (!content || this.triggerElement != elt) {
      return;
    }

    this.detachFromCurrentOwner();
    this.popup.style.display = "";
    this.popup.classList.remove("hb-popup-host");
    // This also works, but transform doesn't even require layout.
    // this.popup.style.left = left + "px";
    // this.popup.style.top = top + "px";
    this.popup.style.transform = `translatey(${top}px) translatex(${left}px)`;
    TrustedHTML.set(this.popup, content);
    this.popupOwner = this.triggerElement;
    // We set aria-owns on the parent role=cell instead of the button.
    this.popupOwner.parentNode.setAttribute("aria-owns", "blame-popup");
    this.popupOwner.setAttribute("aria-expanded", "true");

    // Adjust transform to ensure the popup doesn't go outside the window.
    let popupBox = this.popup.getBoundingClientRect();
    if (popupBox.bottom > window.innerHeight) {
      top -= popupBox.bottom - window.innerHeight;
      this.popup.style.transform = `translatey(${top}px) translatex(${left}px)`;
    }

    if (!isExpansion && !isGC) {
      if (isAnnotate) {
        this.hideCoverageStripDetails();
      } else {
        this.showCoverageStripDetails();
      }
    }
  }

  async generateExpansionContent(elt) {
    const expansions = JSON.parse(elt.dataset.expansions);
    const sym = this.expansionIndex[0];
    const platform = this.expansionIndex[1];
    const jumpref = this.expansionIndex[2];
    const expansion = expansions[sym][platform];
    const onlyOneExpansion = Object.keys(expansions).length == 1 && Object.keys(expansions[sym]).length == 1;
    // (The expansion is the server's HTML, of the expansion's tokens; the rest
    // is escaped here.)
    const escape = TrustedHTML.escape;

    if (jumpref && jumpref.jumps.def) {
      const tree = document.getElementById("data").getAttribute("data-tree");
      const jumpFileName = jumpref.jumps.def.slice(jumpref.jumps.def.lastIndexOf(',') + 1)
      if (onlyOneExpansion) {
        return `Expansion of <span class="symbol" data-symbols="${escape(sym)}">${escape(jumpref.pretty)}</span>:<br><code>${expansion}</code>`;
      } else {
        return `Expansion of <span class="symbol" data-symbols="${escape(sym)}">${escape(jumpref.pretty)}</span> on ${escape(platform)}:<br><code>${expansion}</code>`;
      }
    } else {
      if (onlyOneExpansion) {
        return `Expansion:<br><code>${expansion}</code>`;
      } else {
        return `Expansion on ${escape(platform)}:<br><code>${expansion}</code>`;
      }
    }
  }

  withSiMultiplier(number) {
    const multipliers = [
      [18, "exa",  "E"],
      [15, "peta", "P"],
      [12, "tera", "T"],
      [9,  "giga", "G"],
      [6,  "mega", "M"],
      [3,  "kilo", "k"],
    ];

    for (const [exponent, name, symbol] of multipliers) {
      const threshold = 10**exponent;
      if (number >= threshold) {
        return `${number / threshold}&#x202F;<abbr title="${name}">${symbol}</abbr>`;
      }
    }
    return `${number}`;
  }

  async generateCoverageContent(elt) {
    let content = "<div>";

    if (elt.classList.contains("cov-no-data")) {
      content += `There is no coverage data for this file.`;
      if (document.getElementById("panel-coverage") !== null) {
        content += "<br>";
        content += "Find coverage for other revisions from the Navigation panel.";
      }
    } else if (elt.classList.contains("cov-unknown")) {
      content += `There was coverage data for this file but not for this line.`;
    } else if (elt.classList.contains("cov-interpolated")) {
      content +=
        `This line wasn't instrumented for coverage, but we ` +
        `interpolated coverage for this line to make it visually less ` +
        `distracting.`;
    } else if (elt.classList.contains("cov-uncovered")) {
      content += `This line wasn't instrumented for coverage.`;
    } else {
      const x = parseInt(elt.dataset.coverage, 10);
      if (x === 0) {
        content += `This line was not hit during test runs.`;
      } else {
        if (elt.classList.contains("cov-exact")) {
          const hitCount = x.toLocaleString();
          content += `This line was hit ${hitCount} times per coverage instrumentation.`;
        } else {
          const hitCountMin = this.withSiMultiplier(10 ** (x - 1));
          const hitCountMax = this.withSiMultiplier(10 ** x);
          content +=
            `This line was hit between ${hitCountMin} and ${hitCountMax} times ` +
            `per coverage instrumentation.`;
        }
      }
    }

    content += "</div>";

    return content;
  }

  /**
   * Fetch the commit-info for the given revs, returning a Map from rev to the
   * info.
   */
  async fetchCommitInfos(tree, revs) {
    const missing = revs.filter(rev => !this.commitInfos.has(rev));
    if (missing.length) {
      const response = await fetch(`/${tree}/commit-info/${missing.join(",")}`);
      const infos = await response.json();
      missing.forEach((rev, i) => this.commitInfos.set(rev, infos[i]));
    }
    return this.commitInfos;
  }

  /**
   * Parse the entries of a strip's `data-hyperblame` attribute, whose paths
   * are indices into `info.paths`; see `StripLine::strip_attrs` in
   * `page_blame.rs`.
   */
  parseTokenBlameEntries(attr, info) {
    if (!attr) {
      return [];
    }
    return attr.split(";").map(entry => {
      const [commit, path, tokens] = entry.split(":");
      return {
        commit: parseInt(commit, 10),
        path: info.paths[parseInt(path, 10)],
        tokens,
      };
    });
  }

  /**
   * Parse the removals of a strip's `data-rm-*` attribute, like
   * `parseTokenBlameEntries`.
   */
  /**
   * The links to a commit's pull request and the issues it closes (see
   * `blame::commit_info_json`), the pull request's first, as [text, url]
   * pairs: ex: "PR #13006", "issue #12951", or for another repository's,
   * "issue w3c/hr-time#169".
   */
  reviewLinks(info) {
    // (Only http(s) links.)
    info = {
      pr: TrustedHTML.httpURL(info.pr),
      issues: (info.issues || []).filter(issue => TrustedHTML.httpURL(issue)),
    };
    const links = [];
    const repoOf = url => url.match(/^https:\/\/github\.com\/([^/]+\/[^/]+)\//)?.[1];
    const repo = repoOf(info.pr || "") || repoOf(info.issues?.[0] || "");
    if (info.pr) {
      links.push([`PR #${info.pr.match(/\/([0-9]+)\/?$/)?.[1] || ""}`, info.pr]);
    }
    for (const issue of info.issues || []) {
      const number = issue.match(/\/([0-9]+)\/?$/)?.[1] || "";
      const other = repoOf(issue) != repo ? repoOf(issue) : "";
      links.push([`issue ${other || ""}#${number}`, issue]);
    }
    return links;
  }

  parseRemovals(attr, info) {
    if (!attr) {
      return [];
    }
    return attr.split(";").map(removal => {
      const [commit, path, firstToken, numRemoved, numMoved] =
        removal.split(":").map(x => parseInt(x, 10));
      return {
        commit,
        path: info.paths[path],
        firstToken,
        numRemoved,
        numMoved,
      };
    });
  }

  /**
   * The popup content for a line of the token-centric blame strip: the commits
   * that last changed the line's tokens, newest first, and the removals of
   * tokens within, before, and after the line.
   */
  async generateTokenBlameContent(elt) {
    const data = document.getElementById("data");
    const tree = data.getAttribute("data-tree");
    const encodePath = path => path.split("/").map(encodeURIComponent).join("/");

    // The blame the strip is for (see `HyperblameContexts`).
    const { data: blame, lineno } = HyperblameContexts.forStrip(elt);
    const blameInfo = blame.info;
    const entries = this.parseTokenBlameEntries(elt.dataset.hyperblame, blameInfo);
    let interpolatedCommit = null;
    if (elt.classList.contains("blame-interpolated")) {
      const commitClass = [...elt.classList].find(c => c.startsWith("bc-"));
      interpolatedCommit = parseInt(commitClass.substring(3), 10);
    }

    // Removals before this line are described by the previous line's strip
    // (or the first line's `data-rm-above`).
    const removals = [];
    const prevStrip = blame.stripFor(lineno - 1);
    for (const removal of this.parseRemovals(elt.dataset.rmAbove, blameInfo)) {
      removals.push({ where: "at the start of the file", ...removal });
    }
    for (const removal of this.parseRemovals(prevStrip?.dataset.rmBelow, blameInfo)) {
      removals.push({ where: "between the previous line and this line", ...removal });
    }
    for (const removal of this.parseRemovals(elt.dataset.rmWithin, blameInfo)) {
      removals.push({ where: "within this line", ...removal });
    }
    for (const removal of this.parseRemovals(elt.dataset.rmBelow, blameInfo)) {
      removals.push({ where: "between this line and the next line", ...removal });
    }

    const commits = entries.map(e => e.commit).concat(removals.map(r => r.commit));
    if (interpolatedCommit !== null) {
      commits.push(interpolatedCommit);
    }
    const revs = [...new Set(commits.map(c => blameInfo.commits[c][0]))];
    const infos = await this.fetchCommitInfos(tree, revs);

    // If the request was too slow, we may no longer want to display blame for
    // this element, bail.
    if (this.triggerElement != elt) {
      return;
    }

    const escape = TrustedHTML.escape;
    const commitLinks = (info, rev, path) => {
      // (Its pull request and closed issues first, and the links from its
      // message only if they're http(s) URLs.)
      let links = "Show " + this.reviewLinks(info)
        .map(([name, url]) => `<a href="${escape(url)}">${escape(name)}</a> or `).join("");
      links += `<a href="/${escape(tree)}/diff/${escape(rev)}/${encodePath(path)}">diff</a>`;
      const fulldiff = TrustedHTML.httpURL(info.fulldiff);
      if (fulldiff) {
        links += ` or <a href="${escape(fulldiff)}">full diff</a>`;
      }
      const phab = TrustedHTML.httpURL(info.phab);
      if (phab) {
        let name = "Phabricator revision";
        const m = phab.match(/\/(D[0-9]+)/);
        if (m) {
          name += " " + m[1];
        }
        links += ` or <a href="${escape(phab)}">${escape(name)}</a>`;
      }
      return links;
    };

    let content = "";
    if (!entries.length) {
      content += `<div class="blame-entry">This line has no tokens (it's blank).`;
      if (interpolatedCommit !== null) {
        const rev = blameInfo.commits[interpolatedCommit][0];
        // See `StripLine::strip_attrs` in `page_blame.rs`.
        const neighbors = {
          above: "the line above it, whose tokens were",
          below: "the line below it, whose tokens were",
        }[elt.dataset.interp] || "the lines around it, whose tokens were";
        content += ` It's colored like ${neighbors} last changed in:`;
        content += `<br>${infos.get(rev).header}`;
      }
      content += `</div>`;
    } else if (entries.length > 1) {
      content += `<div class="blame-entry">The tokens of this line were last changed in ${entries.length} commits, newest first.</div>`;
    }

    for (const entry of entries) {
      const rev = blameInfo.commits[entry.commit][0];
      const info = infos.get(rev);
      const path = encodePath(entry.path);
      content += `<div class="blame-entry">`;
      content += info.header;
      content += `<br>${commitLinks(info, rev, entry.path)}`;
      if (info.parent) {
        content += `<br><a href="/${escape(tree)}/rev/${escape(info.parent)}/${path}" class="deemphasize">Show the version before this commit</a>`;
      }
      content += `<br><a href="/${escape(tree)}/rev/${escape(rev)}/${path}#tokens=${escape(entry.tokens)}" class="deemphasize">Show earliest version with these tokens</a>`;
      content += `</div>`;
    }

    for (const removal of removals) {
      const rev = blameInfo.commits[removal.commit][0];
      const info = infos.get(rev);
      const count = removal.numRemoved == 1 ? "1 token was" : `${removal.numRemoved} tokens were`;
      content += `<div class="blame-entry blame-removal">`;
      content += `${count} removed ${removal.where}`;
      if (removal.numMoved) {
        content += ` (${removal.numMoved} moved elsewhere)`;
      }
      content += ` in:<br>${info.header}`;
      if (info.parent) {
        const last = removal.firstToken + removal.numRemoved - 1;
        const tokens = last > removal.firstToken ? `${removal.firstToken}-${last}` : `${removal.firstToken}`;
        content += `<br><a href="/${escape(tree)}/rev/${escape(info.parent)}/${encodePath(removal.path)}#tokens=${escape(tokens)}" class="deemphasize">Show the removed tokens</a>`;
      }
      content += `</div>`;
    }

    return content;
  }

  async generateAnnotateContent(elt) {
    if (elt.dataset.hyperblame !== undefined) {
      return this.generateTokenBlameContent(elt);
    }
    const blame = elt.dataset.blame;
    if (!blame) {
      return `<p class="blame-entry">No blame information available for this line.</p>`;
    }

    const [revs, filespecs, linenos] = blame.split("#");

    const data = document.getElementById("data");
    const path = data.getAttribute("data-path");
    const tree = data.getAttribute("data-tree");

    if (this.prevRevs != revs) {
      let response = await fetch(`/${tree}/commit-info/${revs}`);
      this.prevJson = await response.json();
      this.prevRevs = revs;
    }

    // If the request was too slow, we may no longer want to display blame for
    // this element, bail.
    if (this.triggerElement != elt) {
      return;
    }

    let json = this.prevJson;

    let content = "";
    let revList = revs.split(",");
    let filespecList = filespecs.split(",");
    let linenoList = linenos.split(",");

    // The last entry in the list (if it's not empty) is the real one we want
    // to show. The entries before that were "ignored", so we put them in a
    // hidden box that the user can expand.
    let ignored = [];
    for (let i = 0; i < revList.length; i++) {
      // An empty final entry is used to indicate that all the entries we
      // provided were "ignored" (but we didn't provide more because we hit the
      // max limit).
      if (!revList[i]) {
        break;
      }

      let rendered = "";
      let revPath = filespecList[i] == "%" ? path : filespecList[i];
      const escape = TrustedHTML.escape;
      const href = url => escape(encodeURI(url));
      rendered += `<div class="blame-entry">`;
      // (The server's HTML of the commit's message and author; see the tools'
      // `blame::commit_header`.)
      rendered += json[i].header;

      let diffLink = `/${tree}/diff/${revList[i]}/${revPath}#${linenoList[i]}`;
      // (Its pull request and closed issues first.)
      rendered += "<br>Show " + this.reviewLinks(json[i])
        .map(([name, url]) => `<a href="${escape(url)}">${escape(name)}</a> or `).join("");
      rendered += `<a href="${href(diffLink)}">annotated diff</a>`;

      // (Links from commit messages, ex: their review's, only if they're
      // http(s) URLs.)
      const fulldiff = TrustedHTML.httpURL(json[i].fulldiff);
      if (json[i].fulldiff && fulldiff) {
        rendered += ` or <a href="${escape(fulldiff)}">full diff</a>`;
      }

      const phab = TrustedHTML.httpURL(json[i].phab);
      if (json[i].phab && phab) {
        let name = "Phabricator revision";
        const m = phab.match(/\/(D[0-9]+)/);
        if (m) {
          name += " " + m[1];
        }
        rendered += ` or <a href="${escape(phab)}">${escape(name)}</a>`;
      }

      if (json[i].parent) {
        let parentLink = `/${tree}/rev/${json[i].parent}/${revPath}#${linenoList[i]}`;
        rendered += `<br><a href="${href(parentLink)}" class="deemphasize">Show latest version without this line</a>`;
      }

      let revLink = `/${tree}/rev/${revList[i]}/${revPath}#${linenoList[i]}`;
      rendered += `<br><a href="${href(revLink)}" class="deemphasize">Show earliest version with this line</a>`;
      rendered += "</div>";

      if (i < revList.length - 1) {
        ignored.push(rendered);
      } else {
        content += rendered;
      }
    }

    if (ignored.length) {
      content += `<br><details><summary>${
        ignored.length
      } ignored changesets</summary>${ignored.join("")}</details>`;
    }

    return content;
  }

  get triggerElement() {
    return this._triggerElement;
  }

  set triggerElement(newElement) {
    if (this.triggerElement == newElement) {
      return;
    }
    this._triggerElement = newElement;
    this.update();
  }

  get expansionIndex() {
    return this._expansionIndex;
  }

  set expansionIndex(value) {
    if (this.expansionIndex == value) {
      return;
    }
    this._expansionIndex = value;
    this.update();
  }
})();

/**
 * Colors the token-centric blame strip according to the
 * `Settings.blame.colorMode` setting by generating a stylesheet with rules for
 * each commit's `bc-N`, `sa-N`, `sb-N`, and `sw-N` classes (see
 * `StripLine::strip_attrs` in `page_blame.rs`).  The colors are CSS variables
 * defined in `mozsearch.css`.
 */
var BlameColorizer = new (class BlameColorizer {
  constructor() {
    // (Its rules' stylesheet, and their text; see `TrustedHTML.adoptStyleSheet`.)
    this.sheet = null;
    this.cssText = "";
    // A diff has a blame for each version of the file, and a page of several
    // rendered documents' sections one for each of their files (see
    // `HyperblameContexts` in hyperblame.js, which loads after this), whose
    // strips say which.
    this.isDiff = typeof BLAME_INFOS !== "undefined" || typeof RENDERED_BLAME_INFOS !== "undefined";
    this.infos = typeof BLAME_INFOS !== "undefined" ? BLAME_INFOS
      : typeof RENDERED_BLAME_INFOS !== "undefined" ? RENDERED_BLAME_INFOS
      : typeof BLAME_INFO !== "undefined" ? [BLAME_INFO] : [];
    // What the age mode's ages are from: on a diff's or review's page (with
    // `BLAME_INFOS`), its newest commit's time (its own commit's, or its
    // stack's last's), as a landed review's code, years old by now, would be
    // all the oldest color; elsewhere, now (null).
    this.referenceTime = null;
    if (typeof BLAME_INFOS !== "undefined") {
      const times = this.infos.flatMap(info => info?.commits.map(([_rev, time]) => time) ?? []);
      this.referenceTime = times.length ? Math.max(...times) : null;
    }
    if (this.infos.length) {
      this.apply(Settings.blame.colorMode);
    }
  }

  // The upper bounds of the age buckets, in days, by the age scale setting
  // (each roughly logarithmic, for 7 colors).
  static AGE_SCALES = {
    recent: [1, 7, 30, 91, 182, 365],
    default: [7, 30, 91, 365, 730, 1826],
    long: [30, 365, 730, 1826, 3652, 7305],
  };
  static AUTHOR_COLORS = 12;

  ageBucketDays() {
    return BlameColorizer.AGE_SCALES[Settings.blame.ageScale] ?? BlameColorizer.AGE_SCALES.default;
  }

  /**
   * The age buckets' labels (ex: "< 1 week", "older"), for a legend.
   */
  ageBucketLabels() {
    const span = days => {
      if (days < 7) {
        return days == 1 ? "1 day" : `${days} days`;
      }
      if (days < 30) {
        const weeks = Math.round(days / 7);
        return weeks == 1 ? "1 week" : `${weeks} weeks`;
      }
      if (days < 365) {
        const months = Math.round(days / 30.4);
        return months == 1 ? "1 month" : `${months} months`;
      }
      const years = Math.round(days / 365);
      return years == 1 ? "1 year" : `${years} years`;
    };
    return [...this.ageBucketDays().map(days => `< ${span(days)}`), "older"];
  }

  colorFor(mode, time, author, now) {
    if (mode === "age") {
      const days = (now - time) / 86400;
      const buckets = this.ageBucketDays();
      let bucket = buckets.findIndex(max => days < max);
      if (bucket === -1) {
        bucket = buckets.length;
      }
      return `var(--blame-age-${bucket})`;
    }
    if (mode === "author") {
      return `var(--blame-author-${author % BlameColorizer.AUTHOR_COLORS})`;
    }
    return null;
  }

  /**
   * Color the strip for the changes since a time (ex: a Firefox release's,
   * from the file timeline, see file-timeline.js): the commits since it in a
   * highlight color, and the others not at all, until `apply` again.
   */
  applySince(time) {
    const rules = [];
    this.infos.forEach((info, ctx) => {
      if (!info) {
        return;
      }
      const scope = this.isDiff ? `[data-hb-ctx="${ctx}"]` : "";
      info.commits.forEach(([_rev, commitTime], i) => {
        const color = commitTime >= time ? "var(--blame-since)" : "transparent";
        rules.push(
          `${scope}.bc-${i} { background-color: ${color}; }`,
          `${scope}.sa-${i} { --sa: ${color}; }`,
          `${scope}.sb-${i} { --sb: ${color}; }`,
          `${scope}.sw-${i} { --sw: ${color}; }`
        );
      });
    });
    if (!this.sheet) {
      this.sheet = TrustedHTML.adoptStyleSheet();
    }
    this.cssText = rules.join("\n");
    this.sheet.replaceSync(this.cssText);
    document.documentElement.classList.toggle("blame-colorized", rules.length > 0);
    this.sinceTime = time;
  }

  apply(mode) {
    this.sinceTime = null;
    const now = this.referenceTime ?? Date.now() / 1000;
    const rules = [];
    this.infos.forEach((info, ctx) => {
      if (!info) {
        return;
      }
      // Each blame numbers its own commits.
      const scope = this.isDiff ? `[data-hb-ctx="${ctx}"]` : "";
      info.commits.forEach(([_rev, time, author], i) => {
        const color = this.colorFor(mode, time, author, now);
        if (color) {
          rules.push(
            `${scope}.bc-${i} { background-color: ${color}; }`,
            `${scope}.sa-${i} { --sa: ${color}; }`,
            `${scope}.sb-${i} { --sb: ${color}; }`,
            `${scope}.sw-${i} { --sw: ${color}; }`
          );
        }
      });
    });
    if (!this.sheet) {
      this.sheet = TrustedHTML.adoptStyleSheet();
    }
    this.cssText = rules.join("\n");
    this.sheet.replaceSync(this.cssText);
    document.documentElement.classList.toggle("blame-colorized", rules.length > 0);
  }
})();

// Hover intent: a strip the mouse enters while it's moving across, rather
// than to it, shows its popup only once the mouse slows down or rests over a
// strip (see `BlameStripHoverHandler.isCrossing`).  On pages with two columns
// of code with blame (reviews, bugs' and crash stacks' literate views), the
// mouse crossing from the left column to the right one passed over the right
// one's strips, showing a popup, and then over the popup, which kept it
// (asuth, 2026-12-14).  Moving along a strip (from line to line) isn't
// crossing it.  Speeds are in pixels per millisecond.
const BLAME_HOVER_INTENT = {
  // The pointer's recent movement which its speed is of.
  windowMs: 60,
  // A strip entered moving right faster than this (and more right than up or
  // down) is being crossed.
  rightwardSpeed: 0.3,
  // Moving left, from the code to the strip's right (its popup flickering at
  // worst, rather than staying), only faster than this, and twice as much
  // left as up or down.
  leftwardSpeed: 0.8,
  // Its popup shows once the pointer, over the strip, is slower than this...
  settledSpeed: 0.1,
  // ...or hasn't moved for this long.
  restMs: 120,
};

var BlameStripHoverHandler = new (class BlameStripHoverHandler {
  constructor() {
    // The .blame-strip element the mouse is hovering over.  Clicking on the
    // element will null this out as a means of letting the user get rid of the
    // popup if they didn't actually want to see the pop-up.
    this.mouseElement = null;
    // Set to true if the user clicks on the blame strip. This will keep the
    // keep the popup visible until the user clicks elsewhere.
    this.keepVisible = false;
    // The pointer's recent positions ({ x, y, t }), for its speed, and a
    // strip it entered while crossing, whose popup waits for it to settle
    // (see `BLAME_HOVER_INTENT`).
    this.samples = [];
    this.pending = null;
    this.pendingTimer = 0;
    document.addEventListener("mousemove", event => this.sample(event), {
      capture: true,
      passive: true,
    });

    for (let element of document.querySelectorAll(".blame-strip")) {
      element.addEventListener("mouseenter", this);
      element.addEventListener("mouseleave", this);
      // Use passive listeners for touch, because these elements already
      // disable touch-panning via touch-action properties.
      element.addEventListener("touchstart", this, { passive: true });
      element.addEventListener("touchmove", this, { passive: true });
    }

    for (let element of document.querySelectorAll(".cov-strip")) {
      element.addEventListener("mouseenter", this);
      element.addEventListener("mouseleave", this);
      // Use passive listeners for touch, because these elements already
      // disable touch-panning via touch-action properties.
      element.addEventListener("touchstart", this, { passive: true });
      element.addEventListener("touchmove", this, { passive: true });
    }

    BlamePopup.popup.addEventListener("mouseenter", this);
    BlamePopup.popup.addEventListener("mouseleave", this);
    // Click listener needs to be capturing since whatever is being clicked on
    // (e.g. a code fragment that displays a context menu) may actually
    // consume the event.
    window.addEventListener("click", this, { capture: true });
    window.addEventListener("scroll", this, { passive: true });
  }

  isStripElement(elem) {
    return elem.matches(".blame-strip") || elem.matches(".cov-strip");
  }

  /** Remember where the pointer is (a trusted event's), for its speed. */
  record(event) {
    if (!event.isTrusted) {
      return;
    }
    const t = event.timeStamp;
    this.samples.push({ x: event.clientX, y: event.clientY, t });
    while (this.samples.length > 2 && t - this.samples[0].t > BLAME_HOVER_INTENT.windowMs) {
      this.samples.shift();
    }
  }

  /**
   * The pointer's velocity over its recent movement ({ x, y }), or null if
   * that's too little to tell.
   */
  velocity() {
    if (this.samples.length < 2) {
      return null;
    }
    const first = this.samples[0];
    const last = this.samples[this.samples.length - 1];
    const dt = last.t - first.t;
    if (dt < 8) {
      return null;
    }
    return { x: (last.x - first.x) / dt, y: (last.y - first.y) / dt };
  }

  /**
   * Whether the mouse entered a strip (`event`, its mouseenter) while
   * crossing it, rather than moving to it or along it.  (Synthetic events,
   * ex: the webtests', never are.)
   */
  isCrossing(event) {
    if (!event.isTrusted) {
      return false;
    }
    this.record(event);
    const v = this.velocity();
    if (!v) {
      return false;
    }
    const { rightwardSpeed, leftwardSpeed } = BLAME_HOVER_INTENT;
    if (v.x > 0) {
      return v.x > rightwardSpeed && v.x > Math.abs(v.y);
    }
    return -v.x > leftwardSpeed && -v.x > 2 * Math.abs(v.y);
  }

  /**
   * A mousemove: remembered, and if a strip's popup waits for the pointer to
   * settle over it, shown if it has slowed down, or once it rests.
   */
  sample(event) {
    this.record(event);
    if (!this.pending || event.target !== this.pending) {
      return;
    }
    const v = this.velocity();
    if (v && Math.hypot(v.x, v.y) < BLAME_HOVER_INTENT.settledSpeed) {
      this.showPending();
    } else {
      this.awaitRest();
    }
  }

  awaitRest() {
    clearTimeout(this.pendingTimer);
    this.pendingTimer = setTimeout(() => this.showPending(), BLAME_HOVER_INTENT.restMs);
  }

  cancelPending() {
    clearTimeout(this.pendingTimer);
    this.pending = null;
  }

  /** Show the popup of the strip waiting for the pointer, if it's still over it. */
  showPending() {
    const element = this.pending;
    this.cancelPending();
    if (!element || !element.matches(":hover") || ContextMenu.active || this.keepVisible) {
      return;
    }
    this.mouseElement = element;
    BlamePopup.triggerElement = element;
  }

  handleEvent(event) {
    if (event.type == "touchstart" || event.type == "touchmove") {
      // For touch events, event.target is always the element at which the first touchstart landed. So
      // this condition filters for touch sequences where the touchstart started on a strip element.
      if (this.isStripElement(event.target) && event.touches.length == 1) {
        // Within those touch sequences, update the blame element to whatever is under the touch
        // point, or null if the touch point moves off the strip.
        let elementUnderTouch = document.elementFromPoint(
          event.touches[0].clientX,
          event.touches[0].clientY
        );
        BlamePopup.triggerElement = this.isStripElement(elementUnderTouch)
          ? elementUnderTouch
          : null;
      }
      return;
    }

    // Suppress the blame hover popup if the context menu is visible.
    if (ContextMenu.active) {
      return;
    }

    if (this.keepVisible) {
      if (event.type == "mouseenter" || event.type == "mouseleave") {
        // Ignore mouseenter/mouseleave events if keepVisible is true
        return;
      }
    }

    let clickedOutsideBlameStrip =
      event.type == "click" && !this.isStripElement(event.target);
    if (clickedOutsideBlameStrip && !BlamePopup.triggerElement) {
      // Don't care about clicks outside the blame strip if there's no popup showing.
      return;
    }
    if (clickedOutsideBlameStrip && BlamePopup.popup.contains(event.target)) {
      // Also don't care if the click landed on the blame popup itself (e.g. clicking
      // on a link or expanding the details box in the popup).
      return;
    }

    // Debounced pop-up closer..
    //
    // If the mouse leaves a blame-strip element and doesn't move onto another
    // one within 100ms, close the popup.  Also, if the user clicks on the
    // blame-strip element and doesn't move onto a new element, close the
    // pop-up.
    if (
      event.type == "mouseleave" ||
      event.type == "scroll" ||
      clickedOutsideBlameStrip
    ) {
      // (A strip crossed without settling shows nothing.)
      this.cancelPending();
      this.keepVisible = false;
      this.mouseElement = null;
      setTimeout(() => {
        if (this.mouseElement) {
          return;
        } // Mouse moved somewhere else inside the strip.
        BlamePopup.triggerElement = null;
      }, 100);
    } else {
      // We run this code on either "mouseenter", or on a "click" event where
      // the click landed inside the blame strip. In the latter case we set
      // keepVisible to pin the blame popup open until another click dismisses
      // it, or a scroll event happens (since the popup doesn't move properly with
      // scrolling).
      const isClick = event.type == "click";
      // A click on the same exact element as the last click should toggle the
      // popup closed.  This is important for the screen-reader use-case where
      // inspecting blame details involves hitting enter on the role=button
      // blame cell to toggle the blame popup on and then off.
      //
      // We could check `keepVisible` here but that creates a weird situation
      // when activating via mouse where we get the sequence 1) hover triggers
      // popup, 2) click maintains popup and makes it keepVisible, and then 3)
      // second click hides popup.  By not checking, we get 1) hover triggers
      // popup, 2) click hides popup.
      if (isClick && this.mouseElement === event.target) {
        this.keepVisible = false;
        this.mouseElement = null;
        BlamePopup.triggerElement = null;
        return;
      }
      // A strip the mouse is crossing waits for it to settle over it (see
      // `BLAME_HOVER_INTENT`); the popup of the strip it came from, if any,
      // closes meanwhile, as its mouseleave said.
      if (
        event.type == "mouseenter" &&
        this.isStripElement(event.target) &&
        this.isCrossing(event)
      ) {
        this.pending = event.target;
        this.awaitRest();
        return;
      }
      this.cancelPending();
      this.keepVisible = isClick;
      this.mouseElement = event.target;
      if (this.mouseElement != BlamePopup.popup) {
        BlamePopup.triggerElement = this.mouseElement;
      }
    }
  }
})();
