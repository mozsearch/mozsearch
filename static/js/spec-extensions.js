/**
 * Other specs' extensions of a rendered spec's definitions (asuth,
 * 2026-12-15: "ambient awareness" of "monkey-patches"): their members of its
 * interfaces (ex: other specs' partial interfaces of HTML's
 * `ServiceWorkerGlobalScope`), their patches of its algorithms (ex: "Add the
 * following step to the [=poke=] algorithm, after step 1:"), and their hooks
 * into its steps (ex: web-locks' "Whenever the [=unloading document cleanup
 * steps=] run with a [=/document=], ...").  See the tools'
 * `spec_analyze::extensions`, which finds them, and
 * `format::write_spec_extension_cards`, which writes their cards.
 *
 * The page's data (`SPEC_EXTENSIONS`, see `format_rendered`) has the URL of
 * its file's cards (`cards`) and each extended definition's specs and counts
 * (`targets`), from which this puts a compact note after the definition (its
 * first `dfn` with its symbol: ex: "+1 member · 1 patch, from bindingtest"),
 * which shows the definition's cards (one per extension, by spec: its
 * paragraph or IDL block, rendered, and its members' links) beside the
 * definition's block, and hides them again.  The cards are in the column
 * beside the page (side-cards.js's `SpecSideColumn`), with those of its
 * pull requests' changes in the view with them, or else in a column made
 * when the first are shown, and gone with the last.  (`SpecExtensions.show`
 * puts the notes of such data, as it does the page's, as the page loads.)
 */
window.SpecExtensions = (function () {
  const plural = (n, noun, nouns = `${noun}s`) => `${n} ${n == 1 ? noun : nouns}`;

  // The cards' data, by its URL, fetched once, when a note is first clicked.
  const fetched = new Map();
  const cardsData = url => {
    if (!fetched.has(url)) {
      fetched.set(url, fetch(url).then(response => {
        if (!response.ok) {
          throw new Error(`${url}: ${response.status}`);
        }
        return response.json();
      }));
    }
    return fetched.get(url);
  };

  // The shown cards (each's element, block, and definition), in the notes'
  // order.
  let shown = [];
  let registered = false;

  const definitionName = dfn => dfn.textContent.trim().replace(/\s+/g, " ");

  function card(sym, dfn, block, info) {
    const element = document.createElement("div");
    element.className = `sp-pr-card sp-ext-card sp-ext-${info.kind}`;
    element.dataset.extTarget = sym;
    const header = document.createElement("div");
    header.className = "sp-pr-card-header";
    const spec = document.createElement("a");
    spec.href = info.url;
    spec.textContent = info.spec;
    spec.title = "Go to this extension in its spec's rendered view";
    const what = document.createElement("span");
    what.className = "sp-ext-what";
    const name = definitionName(dfn);
    if (info.kind == "members") {
      const members = info.members || [];
      what.append(`adds ${members.length == 1 ? "a member" : `${members.length} members`} to ${name}: `);
      members.slice(0, 8).forEach(([member, url], i) => {
        const link = document.createElement("a");
        link.href = url;
        link.textContent = member;
        what.append(i ? ", " : "", link);
      });
      if (members.length > 8) {
        what.append(`, and ${members.length - 8} more`);
      }
    } else if (info.kind == "patch") {
      what.textContent = `patches ${name}${info.step ? `, ${info.step}` : ""}:`;
    } else {
      // (ex: "hooks into run a worker, when its event loop is destroyed (its
      // agent terminates):", for a hook into an agent's termination.)
      what.textContent = `hooks into ${name}${info.step ? `, ${info.step}` : ""}:`;
    }
    header.append(spec, " ", what);
    element.append(header);
    if (info.context) {
      // (Where it is: its section and its algorithm's step; see the tools'
      // `ExcerptBlock::context`.)
      const context = document.createElement("div");
      context.className = "sp-pr-card-note sp-ext-context";
      TrustedHTML.set(context, `in ${info.context}`, { images: false });
      element.append(context);
    }
    const body = document.createElement("div");
    if (info.html) {
      // (Styled as the page's blocks are; see .sp-pr-card-body.  The index's
      // excerpt of its block, whose images are links; see the tools'
      // `spec_excerpt_blocks`.)
      body.className = "sp-pr-card-body rendered-doc rendered-spec";
      TrustedHTML.set(body, info.html, { images: false });
    } else {
      body.className = "sp-pr-card-body sp-ext-text";
      body.textContent = info.text || "";
    }
    element.append(body);
    // (Hovering over it marks the definition it extends.)
    element.addEventListener("mouseenter", () => dfn.classList.add("sp-ext-hovered"));
    element.addEventListener("mouseleave", () => dfn.classList.remove("sp-ext-hovered"));
    return { element, block, sym };
  }

  async function showCards(url, sym, dfn, note) {
    note.setAttribute("aria-busy", "true");
    let all;
    try {
      all = await cardsData(url);
    } catch (e) {
      console.error(e);
      note.removeAttribute("aria-busy");
      note.title = "Its extensions couldn't be loaded.";
      return;
    }
    note.removeAttribute("aria-busy");
    const block = SpecSideColumn.blockOf(dfn);
    const column = SpecSideColumn.column();
    if (!block || !column || note.getAttribute("aria-expanded") == "true") {
      return;
    }
    const made = (all[sym] || []).map(info => card(sym, dfn, block, info));
    column.append(...made.map(each => each.element));
    shown.push(...made);
    note.setAttribute("aria-expanded", "true");
    SpecSideColumn.place();
  }

  function hideCards(sym, note) {
    for (const each of shown.filter(each => each.sym == sym)) {
      each.element.remove();
    }
    shown = shown.filter(each => each.sym != sym);
    note.setAttribute("aria-expanded", "false");
    SpecSideColumn.place();
  }

  // Put the notes of `data`'s extended definitions (see `SPEC_EXTENSIONS`)
  // after them.
  function show(data) {
    const doc = document.getElementById("rendered-doc");
    if (!data || !doc || !window.SpecSideColumn) {
      return;
    }
    if (!registered) {
      registered = true;
      SpecSideColumn.register({ prepare: () => shown });
    }
    for (const [sym, target] of Object.entries(data.targets || {})) {
      addNote(data.cards, doc, sym, target);
    }
  }

  function addNote(url, doc, sym, target) {
    const dfn = [...doc.querySelectorAll("dfn[data-symbols]")].find(dfn => dfn.dataset.symbols == sym);
    if (!dfn || doc.querySelector(`.sp-ext-note[data-ext-target="${CSS.escape(sym)}"]`)) {
      return;
    }
    const parts = [];
    if (target.members) {
      parts.push(`+${plural(target.members, "member")}`);
    }
    if (target.patches) {
      parts.push(plural(target.patches, "patch", "patches"));
    }
    if (target.hooks) {
      parts.push(plural(target.hooks, "hook"));
    }
    const specs = target.specs || [];
    const note = document.createElement("button");
    note.type = "button";
    note.className = "sp-ext-note";
    note.dataset.extTarget = sym;
    note.setAttribute("aria-expanded", "false");
    note.textContent = `${parts.join(" · ")}, from ${specs.length == 1 ? specs[0] : plural(specs.length, "spec")}`;
    note.title = `Other specs extend ${definitionName(dfn)}: ${specs.join(", ")}.  ` +
      "Click to show (or hide) their extensions beside the page.";
    note.addEventListener("click", event => {
      event.preventDefault();
      event.stopPropagation();
      if (note.getAttribute("aria-expanded") == "true") {
        hideCards(sym, note);
      } else {
        showCards(url, sym, dfn, note);
      }
    });
    dfn.after(note);
  }

  show(window.SPEC_EXTENSIONS);
  return { show };
})();
