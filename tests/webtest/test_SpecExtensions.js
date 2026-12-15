"use strict";

// Other specs' extensions of a rendered spec's definitions (see
// tools/src/spec_analyze/extensions.rs, tools/src/format.rs's
// `write_spec_extension_cards`, and static/js/spec-extensions.js): the ReSpec
// fixture tests/tests/files/specs/bindings/ adds a member to the ReSpec
// fixture's (tests/tests/files/specs/respec/) Gizmo interface (its `partial
// interface Gizmo`), patches its poke algorithm ("Add the following step to the
// poke algorithm, after step 1:"), hooks into it ("Whenever the poke steps
// run for a gizmo, ..."), and into an agent's termination ("When an agent
// terminates, ...").  Their notes after the definitions show their cards
// beside the page, in the column of the pull requests' changes in the view
// with them (see side-cards.js's `SpecSideColumn`).

const GIZMO = "SPEC_examplerespec_dom@2Dgizmo";
const POKE = "SPEC_examplerespec_dfn@2Dpoke";

function doc() {
  return frame.contentDocument;
}

const note = sym => doc().querySelector(`.sp-ext-note[data-ext-target="${sym}"]`);
const cardsOf = sym => [...doc().querySelectorAll(`.sp-ext-card[data-ext-target="${sym}"]`)];
const rect = element => element.getBoundingClientRect();
const blockOf = element => frame.contentWindow.SpecSideColumn.blockOf(element);

add_task(async function test_SpecExtensionNotes() {
  await TestUtils.loadPath("/tests/rendered/specs/respec/index.html");
  await waitForCondition(() => note(GIZMO) && note(POKE), "The definitions' notes are added");
  const gizmo = note(GIZMO);
  const gizmoDfn = gizmo.previousElementSibling;
  is(gizmoDfn?.dataset.symbols, GIZMO, "The Gizmo interface's definition is followed by a note");
  is(gizmo.textContent, "+1 member, from bindingtest", "saying which spec adds how many members to it");
  ok(gizmo.title.includes("bindingtest"), "naming the specs in its title");
  is(gizmo.getAttribute("aria-expanded"), "false", "and showing nothing yet");
  const poke = note(POKE);
  is(poke.textContent, "1 patch · 1 hook, from bindingtest",
     "The poke algorithm's note says another spec patches it and hooks into it");
  ok(!doc().querySelector(".sp-pr-column"), "There's no column beside the page yet");

  // Its members' card, beside the definition, in a column made for it.
  gizmo.click();
  await waitForCondition(() => cardsOf(GIZMO).length, "The note shows its cards");
  is(gizmo.getAttribute("aria-expanded"), "true", "The note says it's showing them");
  const view = doc().querySelector(".sp-side-view");
  ok(view?.contains(doc().getElementById("rendered-doc")), "The page is in a view with a column beside it");
  const [members] = cardsOf(GIZMO);
  is(cardsOf(GIZMO).length, 1, "One card, of the spec adding members");
  ok(view.querySelector(".sp-pr-column").contains(members), "in the column");
  ok(members.classList.contains("sp-ext-members"), "of its members");
  const specLink = members.querySelector(".sp-pr-card-header > a");
  is(specLink?.textContent, "bindingtest", "Its header names the spec");
  ok(specLink?.getAttribute("href").startsWith("/tests/rendered/specs/bindings/index.html"),
     "linking to its extension in its rendered view");
  ok(members.querySelector(".sp-ext-what").textContent.startsWith("adds a member to "),
     "and says it adds a member");
  const reset = [...members.querySelectorAll(".sp-ext-what a")].find(a => a.textContent == "reset");
  ok(reset?.getAttribute("href").startsWith("/tests/rendered/specs/bindings/index.html"),
     "linking to the member's definition");
  ok(members.querySelector(".sp-pr-card-body")?.textContent.includes("partial interface Gizmo"),
     "Its body is the spec's IDL block, rendered");
  ok(Math.abs(rect(members).top - rect(blockOf(gizmoDfn)).top) < 2, "It's beside the definition's block");
  members.dispatchEvent(new frame.contentWindow.MouseEvent("mouseenter"));
  ok(gizmoDfn.classList.contains("sp-ext-hovered"), "Hovering over it marks the definition");
  members.dispatchEvent(new frame.contentWindow.MouseEvent("mouseleave"));
  ok(!gizmoDfn.classList.contains("sp-ext-hovered"), "until it's left");

  // The patch's card, and the hook's below it, beside the algorithm.
  poke.click();
  await waitForCondition(() => cardsOf(POKE).length == 2, "The other note shows its cards");
  const [patch, hook] = cardsOf(POKE);
  ok(patch.classList.contains("sp-ext-patch"), "The patch's card is first");
  ok(patch.querySelector(".sp-ext-what").textContent.includes("after step 1"), "saying where its step goes");
  ok(patch.querySelector(".sp-pr-card-body").textContent.includes("Add the following step to the"),
     "with its instructions");
  ok(hook.classList.contains("sp-ext-hook"), "The hook's card is next");
  ok(hook.querySelector(".sp-ext-what").textContent.startsWith("hooks into"), "saying it hooks into it");
  ok(hook.querySelector(".sp-pr-card-body").textContent.includes("Whenever the"), "with its paragraph");
  const pokeDfn = poke.previousElementSibling;
  ok(Math.abs(rect(patch).top - rect(blockOf(pokeDfn)).top) < 2, "They're beside the algorithm's block");
  ok(rect(hook).top >= rect(patch).bottom - 1, "the hook's below the patch's");
  ok(rect(patch).top >= rect(members).bottom - 1, "and both below the members' card");

  // Hiding them all leaves the page as it was.
  gizmo.click();
  await waitForCondition(() => !cardsOf(GIZMO).length, "Clicking the note again hides its cards");
  is(gizmo.getAttribute("aria-expanded"), "false", "The note says they're hidden");
  is(cardsOf(POKE).length, 2, "The other note's stay");
  poke.click();
  await waitForCondition(() => !doc().querySelector(".sp-side-view"), "The column goes with the last cards");
  ok(!doc().querySelector(".sp-pr-column, .sp-pr-space"), "with the spaces beside it");
});

// A hook into an agent's termination (the bindings fixture's "When an agent
// terminates, ...") is a hook into the worker algorithms ("run a worker" and
// "terminate a worker", the ReSpec fixture's here, HTML's in the forest).
add_task(async function test_SpecExtensionAgentTermination() {
  const RUN = "SPEC_examplerespec_dfn@2Drun@2Da@2Dworker";
  const TERMINATE = "SPEC_examplerespec_dfn@2Dterminate@2Da@2Dworker";
  await TestUtils.loadPath("/tests/rendered/specs/respec/index.html");
  await waitForCondition(() => note(RUN) && note(TERMINATE), "The worker algorithms' notes are added");
  is(note(RUN).textContent, "1 hook, from bindingtest", "Run a worker's note says another spec hooks into it");
  is(note(TERMINATE).textContent, "1 hook, from bindingtest", "and terminate a worker's");
  note(RUN).click();
  await waitForCondition(() => cardsOf(RUN).length, "The note shows its card");
  const [hook] = cardsOf(RUN);
  is(hook.querySelector(".sp-ext-what").textContent,
     "hooks into run a worker, when its event loop is destroyed (its agent terminates):",
     "Its card says when it runs");
  ok(hook.querySelector(".sp-pr-card-body").textContent.includes("When an agent terminates"),
     "with its paragraph");
  note(RUN).click();
  await waitForCondition(() => !doc().querySelector(".sp-side-view"), "Clicking the note again hides it");
});

// A hook is its target's call of the steps it runs (see the tools'
// `extensions::hook_edges`): the poke algorithm's view has the bindings
// fixture's "reset the binding test", which its hook into poke runs, after
// the algorithms poke calls, as a hook's.
add_task(async function test_SpecExtensionHookInAlgorithmView() {
  await TestUtils.loadPath("/tests/algorithm/SPEC_examplerespec_dfn@2Dpoke");
  const headings = [...doc().querySelectorAll(".sp-called-heading")];
  const reset = headings.find(h => h.textContent.includes("reset the binding test"));
  ok(reset, "The algorithm's view has the steps the hook into it runs");
  is(reset?.querySelector(".sp-called-hook")?.textContent, "hook", "labeled as a hook's");
  ok(headings.indexOf(reset) == headings.length - 1 ||
     headings.slice(headings.indexOf(reset) + 1).every(h => h.querySelector(".sp-called-hook")),
     "after the algorithms it calls");
  const map = doc().querySelector("#sp-algorithm-map svg");
  ok(map?.querySelector("g.edge path[stroke-dasharray]"), "Its map's edge to them is dashed");
});

// In the view of a spec's pull requests' changes, the notes' cards go in the
// same column as the pull requests' cards.  (The specpr tree's specs extend
// none of each other's definitions, so this gives the Wattsi spec's "twist"
// definition a hook, by spec-extensions.js's `SpecExtensions.show`, with the
// cards' fetch answered by the test.)
add_task(async function test_SpecExtensionsWithPullRequests() {
  await TestUtils.loadPath("/specpr/spec-prs");
  if (!doc().querySelector(".spec-prs-repos")) {
    // (As test_SpecPullRequestView's `prepare`.)
    doc().querySelector(".spec-prs-sync-button")?.click();
    await waitForCondition(() => doc()?.querySelector(".spec-prs-repos, .spec-prs-error"),
                           "Syncing finishes", 500, 240);
  }
  await TestUtils.loadPath("/specpr/rendered-prs/gizmo/source");
  await waitForCondition(() => doc().body.classList.contains("sp-prs-loaded"),
                         "Its pull requests' changes load");
  const win = frame.contentWindow;
  const column = doc().querySelector(".sp-pr-column");
  const prCards = [...column.querySelectorAll(".sp-pr-card[data-pr]")].filter(card => !card.hidden);
  const conflict = prCards.find(card => card.dataset.pr == "2");
  const added = prCards.find(card => card.dataset.pr == "1");
  ok(conflict && added, "The view has pull request 2's card (beside \"twist\") and 1's (after \"sprocket\")");

  const twist = [...doc().querySelectorAll("#rendered-doc dfn[data-symbols]")]
    .find(dfn => dfn.textContent.trim() == "twist");
  const sym = twist.dataset.symbols;
  const twistBlock = blockOf(twist);
  ok(Math.abs(rect(conflict).top - rect(twistBlock).top) < 2, "Pull request 2's card is beside twist's block");
  const CARDS = "/specpr/spec-extensions/test-cards.json";
  const fetch = win.fetch;
  win.fetch = (url, ...rest) => url == CARDS
    ? Promise.resolve(new win.Response(JSON.stringify({
      [sym]: [{
        kind: "hook",
        spec: "gizmo-gears",
        url: "/specpr/rendered/gizmo/bs/index.bs#gears",
        text: "Whenever a gizmo is twisted, turn its gears.",
      }],
    })))
    : fetch.call(win, url, ...rest);
  win.SpecExtensions.show({
    cards: CARDS,
    targets: { [sym]: { specs: ["gizmo-gears"], members: 0, patches: 0, hooks: 1 } },
  });
  await waitForCondition(() => note(sym), "The definition's note is added");
  is(note(sym).textContent, "1 hook, from gizmo-gears", "saying another spec hooks into it");

  note(sym).click();
  await waitForCondition(() => cardsOf(sym).length, "The note shows its card");
  const [hook] = cardsOf(sym);
  is(hook.parentElement, column, "in the pull requests' column");
  ok(!doc().querySelector(".sp-side-view"), "rather than a column of its own");
  is(hook.querySelector(".sp-pr-card-body").textContent, "Whenever a gizmo is twisted, turn its gears.",
     "Without its block's rendering, it has its text");
  ok(rect(hook).top >= rect(conflict).bottom - 1, "It's below the pull request's card beside the same block");
  ok(rect(added).top >= rect(hook).bottom - 1, "and above the next block's");
  const sprocket = [...doc().querySelectorAll("#rendered-doc .rd-block")]
    .find(block => block.textContent.includes("drives a gizmo"));
  ok(Math.abs(rect(added).top - rect(sprocket).top) < 2, "which is still beside its block");
  const shown = [...column.querySelectorAll(".sp-pr-card")].filter(card => !card.hidden)
    .sort((a, b) => rect(a).top - rect(b).top);
  ok(shown.every((card, i) => !i || rect(card).top >= rect(shown[i - 1]).bottom - 1),
     "No cards overlap");

  note(sym).click();
  await waitForCondition(() => !cardsOf(sym).length, "Clicking the note again hides its card");
  ok(doc().querySelector(".sp-pr-column") === column, "The pull requests' column stays");
  ok(Math.abs(rect(added).top - rect(sprocket).top) < 2, "with its cards beside their blocks");
  win.fetch = fetch;
});
