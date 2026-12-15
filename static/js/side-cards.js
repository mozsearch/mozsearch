/**
 * Cards beside the blocks of a rendered document: a spec's algorithm view's
 * citations of its steps (see `format::write_algorithm_view`), and a spec's
 * page's pull requests' changes (see spec-pr-view.js).  `placeSideCards`
 * positions each column's cards (absolutely, in their column, in order), each
 * beside its block, or for one without, below the card before it, pushing the
 * blocks down with spaces where the cards before them need the room, and
 * stacking the cards beside the same block.  Its options:
 * - `doc`: the document, whose spaces (of the class `spaceClass`) it removes
 *   first;
 * - `columns`: each column's element (`aside`) and cards (`cards`, each's
 *   `element` and `block`), in order;
 * - `blocks`: the cards' blocks, in the document's order;
 * - `spaceBefore(block, previous)`: makes a space before a block (after the
 *   block before it with cards, `previous`), of the class `spaceClass`;
 * - `gap(card)`: the room above a card below another (ex: none for a card
 *   continuing the one before it);
 * - `beforePut(card, at)`: what a card shows (which changes its height) when
 *   it's put at `at` (ex: whether its header shows), if anything.
 * Cards of blocks later in the document than the next ones' (ex: of an
 * algorithm's steps cited out of order) go below the cards before them.
 */
window.placeSideCards = function ({ doc, columns, blocks, spaceClass, spaceBefore, gap, beforePut }) {
  for (const space of doc.querySelectorAll(`.${spaceClass}`)) {
    space.remove();
  }
  const order = new Map(blocks.map((block, i) => [block, i]));
  const tops = columns.map(({ aside }) => aside.getBoundingClientRect().top);
  const bottoms = columns.map(() => null);
  const next = columns.map(() => 0);
  const floor = (c, card) => (bottoms[c] === null ? 0 : bottoms[c] + gap(card));
  const put = (c, card, at) => {
    beforePut?.(card, at);
    card.element.style.top = `${at}px`;
    bottoms[c] = at + card.element.offsetHeight;
  };
  let previous = null;
  for (const block of blocks) {
    // (Each column's cards before its block's, but those of later blocks.)
    const goals = [];
    columns.forEach(({ cards }, c) => {
      while (next[c] < cards.length && cards[next[c]].block !== block &&
             !(order.get(cards[next[c]].block) > order.get(block))) {
        const card = cards[next[c]++];
        put(c, card, floor(c, card));
      }
      if (cards[next[c]]?.block === block) {
        goals.push(tops[c] + floor(c, cards[next[c]]));
      }
    });
    if (!goals.length) {
      continue;
    }
    const goal = Math.max(...goals);
    let top = block.getBoundingClientRect().top;
    if (goal > top + 1) {
      const space = spaceBefore(block, previous);
      space.style.height = `${Math.round(goal - top)}px`;
      // (Less its margins' collapsing.)
      const moved = block.getBoundingClientRect().top;
      space.style.height = `${Math.max(0, Math.round(2 * goal - top - moved))}px`;
      top = block.getBoundingClientRect().top;
    }
    columns.forEach(({ cards }, c) => {
      while (cards[next[c]]?.block === block) {
        const card = cards[next[c]++];
        put(c, card, Math.max(top - tops[c], floor(c, card)));
      }
    });
    previous = block;
  }
  columns.forEach(({ aside, cards }, c) => {
    while (next[c] < cards.length) {
      const card = cards[next[c]++];
      put(c, card, floor(c, card));
    }
    aside.style.minHeight = `${bottoms[c] ?? 0}px`;
  });
};

/**
 * The column of cards beside a rendered spec's page, which its sources share
 * (asuth, 2026-12-15): its pull requests' changes (spec-pr-view.js, in the
 * view with them) and other specs' extensions of its definitions
 * (spec-extensions.js), so that, in the view with its pull requests, the
 * extensions' cards go in among theirs.  Each source registers a provider
 * (`register`), whose `prepare()` returns its shown cards (each's `element`,
 * in the column, and `block`, of the page's blocks; see `blockOf`), in its
 * order, and whose optional `after()` runs once they're placed (ex: the
 * pull requests' highlights).  `place` (and `schedule`, at the next frame)
 * places all of them, by their blocks' order on the page, each source's
 * cards beside the same block in its order, the sources' in their
 * registrations' order.  The column is the view's (`.sp-pr-column`), or,
 * on a page without one, made beside the page when a source asks for it
 * (`column()`), with the page in a `.sp-prs-view`.
 */
window.SpecSideColumn = (function () {
  const providers = [];
  let scheduled = false;
  let observing = false;
  const page = () => document.getElementById("rendered-doc");

  // The page's blocks (those of its marks of their lines; see the tools'
  // `format_rendered`), each's place in their order (its last mark's).
  // (Once: a big spec's page has tens of thousands, and the cards' spaces
  // and notes have none.)
  let places = null;
  function order() {
    if (!places) {
      const doc = page();
      places = new Map();
      let i = 0;
      for (const mark of doc ? doc.querySelectorAll("[data-rd-lines]") : []) {
        if (Number(mark.dataset.rdLines.split("-")[0])) {
          places.set(mark.closest("tr") || mark.parentElement, i++);
        }
      }
    }
    return places;
  }
  const blocks = () => [...order()].sort((a, b) => a[1] - b[1]).map(([block]) => block);

  // The innermost of the page's blocks with `element`, if any.
  function blockOf(element) {
    let best = null;
    for (const block of blocks()) {
      if (block.contains(element) && (!best || best.contains(block))) {
        best = block;
      }
    }
    return best;
  }

  function column() {
    let aside = document.querySelector(".sp-pr-column");
    const doc = page();
    if (!aside && doc) {
      const view = document.createElement("div");
      view.className = "sp-prs-view sp-side-view";
      doc.before(view);
      view.append(doc);
      aside = document.createElement("aside");
      aside.className = "sp-pr-column";
      aside.setAttribute("aria-label", "Cards beside the page");
      view.append(aside);
      // (Placed again when the page's width changes, which its height does
      // as the cards' spaces go in.)
      if (!observing) {
        observing = true;
        let width = doc.clientWidth;
        new ResizeObserver(() => {
          if (doc.clientWidth != width) {
            width = doc.clientWidth;
            schedule();
          }
        }).observe(doc);
        document.fonts?.ready.then(schedule);
      }
    }
    return aside;
  }

  // (The space before a block, as a row in tables.)
  function spaceBefore(block) {
    const row = block.tagName == "TR";
    const space = document.createElement(row ? "tr" : "div");
    space.className = "sp-pr-space";
    space.setAttribute("aria-hidden", "true");
    if (row) {
      space.append(document.createElement("td"));
    }
    block.before(space);
    return space;
  }

  function place() {
    const doc = page();
    const aside = document.querySelector(".sp-pr-column");
    if (!doc || !aside) {
      return;
    }
    const ranks = order();
    const cards = providers
      .flatMap((provider, p) => provider.prepare().map((card, c) => ({ card, p, c })))
      .filter(({ card }) => ranks.has(card.block))
      .sort((a, b) => (ranks.get(a.card.block) - ranks.get(b.card.block)) || (a.p - b.p) || (a.c - b.c))
      .map(({ card }) => card);
    placeSideCards({
      doc,
      columns: [{ aside, cards }],
      blocks: [...new Set(cards.map(card => card.block))],
      spaceClass: "sp-pr-space",
      spaceBefore,
      gap: () => 6,
    });
    for (const provider of providers) {
      provider.after?.();
    }
    // (A column made for the cards goes once they're all gone.)
    const view = aside.closest(".sp-side-view");
    if (view && !aside.children.length) {
      view.before(doc);
      view.remove();
    }
  }

  function schedule() {
    if (!scheduled) {
      scheduled = true;
      requestAnimationFrame(() => {
        scheduled = false;
        place();
      });
    }
  }

  function register(provider) {
    providers.push(provider);
  }

  return { register, place, schedule, column, blockOf };
})();
