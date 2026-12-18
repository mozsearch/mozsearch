"use strict";
// webtest-group: trydelta-push (they import it)
// webtest-timeout: 240 (it imports pushes, with their semantic analysis)

// A try push's review view (the `try-review:` query; see the tools'
// try_review.rs and static/js/try-review.js): the trydelta tree's push
// 0123456789ab (see test_TryDelta.js) changes Widget::Frob's signature (in
// widget.h and widget.cpp), adds Widget::Wobble and wobbler.cpp, which calls
// it, and changes unpoke.cpp's implementation of a spec's algorithm; its one
// patch's changes are in the order to read them, definitions first, and each
// part has review marks, kept in the browser.

const PUSH = "0123456789ab";

function doc() {
  return frame.contentDocument;
}

async function importPush() {
  await TestUtils.loadPath(`/trydelta/try/hg/${PUSH}`);
  if (!doc().querySelector("#try-review")) {
    doc().querySelector(".try-import-button").click();
    await waitForCondition(() => doc()?.querySelector("#try-review"),
                           "The push is imported", 500, 240);
  }
}

// (The review's record, from an earlier run, removed; see review-state.js.)
async function removeReview() {
  // (Not opening the database if there's none, which would make it, without
  // its store.)
  const databases = await indexedDB.databases();
  if (!databases.some(db => db.name == "searchfox-review")) {
    return;
  }
  await new Promise(resolve => {
    const request = indexedDB.open("searchfox-review");
    request.onsuccess = () => {
      const db = request.result;
      if (!db.objectStoreNames.contains("reviews")) {
        db.close();
        resolve();
        return;
      }
      const transaction = db.transaction("reviews", "readwrite");
      transaction.objectStore("reviews").delete(`trydelta/try/${PUSH}`);
      transaction.oncomplete = () => { db.close(); resolve(); };
      transaction.onerror = () => { db.close(); resolve(); };
    };
    request.onerror = () => resolve();
  });
}

// (The push's page, which is its review once it's imported, as the
// `try-review:` query's.)
async function loadReview() {
  await TestUtils.loadPath(`/trydelta/try/hg/${PUSH}`);
  await waitForCondition(() => doc().querySelector("#try-review[data-review-ready]"),
                         "The review's marks are loaded");
}

// (A part's strip: a source card's own, after its heading, or for a part
// shown by its mark's button, ex: a patch, the strip the button opens.)
function strip(part) {
  const own = doc().querySelector(`.review-strip[data-part="${part}"]`);
  if (own) {
    return own;
  }
  doc().querySelector(`.review-state[data-part="${part}"] .review-state-button`)?.click();
  return doc().querySelector(`.review-strip[data-part="${part}"]`);
}

function markButton(part, state) {
  return strip(part).querySelector(`.review-mark[data-state="${state}"]`);
}

add_task(async function test_TryReview() {
  await removeReview();
  await importPush();
  await waitForCondition(() => doc().querySelector("#try-review[data-review-ready]"),
                         "The push's page, once it's imported, is its review, with its marks");
  is(doc().querySelector("#query")?.value, `try-review:${PUSH}`, "which is its query's");

  const patches = doc().querySelectorAll(".tr-patch");
  is(patches.length, 1, "It has the push's patch");
  ok(patches[0].querySelector(".tr-patch-summary").textContent.includes("wobble"),
     "with its summary");
  ok(doc().querySelector(".breadcrumbs .tr-crumbs a")?.textContent.includes("try push"),
     "The breadcrumbs lead back to the push's page");

  // (Its sections, in the order to read them: definitions before uses.)
  const sections = [...patches[0].querySelectorAll(".tr-section")].map(s => s.dataset.section);
  ok(sections.indexOf("definitions") == 0, "Its definitions come first");
  const definitions = patches[0].querySelector('.tr-section[data-section="definitions"]');
  const definitionFiles = [...definitions.querySelectorAll(".tr-file")].map(f => f.dataset.path);
  ok(definitionFiles.includes("widget.h"), "with the header");
  ok(definitionFiles.includes("wobbler.cpp"), "and the file it adds");
  ok(definitions.querySelector('.tr-def [title*="Wobble"]'),
     "and the definition it adds, under its class");
  const wobbler = definitions.querySelector('.tr-file[data-path="wobbler.cpp"]');
  ok(wobbler.querySelector(".now-code.now-only .tr-added"),
     "A new file's hunks have only their code now");

  // (Each hunk's code, then and now.)
  const pair = definitions.querySelector('.tr-file[data-path="widget.h"] .then-now');
  ok(pair?.querySelector(".then-code .tr-removed") && pair?.querySelector(".now-code .tr-added"),
     "A changed file's hunks have their code then and now");
  ok(wobbler.querySelector('.now-code .tr-text span[class^="syn_"]') &&
     doc().querySelector('.then-code .tr-text span[class^="syn_"]'),
     "with its syntax highlighted, as the source listings' is, then and now");
  // (Its lines are source listing rows: the rebased commits' code, with
  // the symbols of the listings of the indexed revision (now) and of the
  // push's rebased head (patched), and blame strips by their revisions'
  // token-centric blame.)
  const win = frame.contentWindow;
  const header = definitions.querySelector('.tr-file[data-path="widget.h"]');
  ok(header.querySelector(".now-code .source-line-with-number .blame-strip[data-hb-ctx]") &&
     header.querySelector(".then-code .source-line-with-number .blame-strip[data-hb-ctx]") &&
     Array.isArray(win.BLAME_INFOS),
     "Its lines have blame strips then and now, by their revisions' blame");
  ok(header.querySelector('.now-code[data-sym-info="patched"] [data-symbols]') &&
     header.querySelector('.then-code[data-sym-info="now"] [data-symbols]') &&
     Object.keys(win.SYM_INFOS?.patched ?? {}).length > 0 &&
     Object.keys(win.SYM_INFOS?.now ?? {}).length > 0,
     "and their symbols, now (the indexed revision's) and patched (the push's)");

  const modes = [...doc().querySelectorAll(".tr-head .then-now-modes button")].map(b => b.textContent);
  is(modes.join(", "), "Now, Patched, Now & Patched",
     "and the choice of the code now (before each patch), patched, or both");

  // (Source cards have their strips after their headings; a definition's
  // only hunk is folded onto its heading.)
  const fileHead = definitions.querySelector('.tr-file[data-path="widget.h"] .tr-file-head');
  ok(fileHead.lastElementChild?.classList.contains("review-strip"),
     "A file's card has its strip after its heading");

  // (A file's heading sticks under its section's, which sticks under its
  // patch's; see try-review.js's `measureHeads`.)
  const sectionHead = definitions.querySelector(".tr-section-head");
  const patchHead = patches[0].querySelector(".tr-patch-head");
  const top = element => parseFloat(win.getComputedStyle(element).top);
  is(win.getComputedStyle(fileHead).position, "sticky", "A file's heading sticks");
  ok(Math.abs(top(fileHead) - (top(sectionHead) + sectionHead.offsetHeight)) < 1 &&
     Math.abs(top(sectionHead) - (top(patchHead) + patchHead.offsetHeight)) < 1,
     `under its section's, which sticks under its patch's (${top(patchHead)}, ${top(sectionHead)}, ${top(fileHead)})`);

  // (Changed words' marks are underlined, a pixel thick, and fainter on a
  // line all of whose words are marked, as test_TryReviewMovedLines checks;
  // see try_review.rs's `mark_word_changes`.)
  const mark = doc().querySelector(".tr-line:not(.tr-all-marked) mark.tr-word-added");
  const markStyle = mark && win.getComputedStyle(mark);
  ok(markStyle?.textDecorationLine == "underline" && markStyle.textDecorationThickness == "1px",
     `Changed words are underlined (${markStyle?.textDecorationLine} ${markStyle?.textDecorationThickness})`);
  is(win.getComputedStyle(doc().querySelector(".try-review .now-code")).borderTopStyle, "none",
     "(The code has no border)");
  ok(parseFloat(win.getComputedStyle(doc().querySelector(".try-review .now-code")).paddingBottom) >= 2,
     "but room below its last line for its marks' underlines, which its scrolling box would clip");
  ok(doc().querySelector(".tr-def > .tr-hunk-folded") &&
     doc().querySelector(".tr-def-head > .tr-hunk-lines"),
     "and a definition with one hunk has its lines on its heading");

  // (A patch's heading has a button of its mark, grey while it's unseen.)
  const state = patches[0].querySelector(".tr-patch-head .review-state-button");
  const icon = state?.querySelector('.review-icon[data-mark="unseen"]');
  ok(icon, "A patch's heading has a button of its mark, unseen at first");
  ok(frame.contentWindow.getComputedStyle(icon).filter.includes("grayscale"), "in grey");

  // (The review's marks.)
  const patch = patches[0].dataset.part;
  const file = definitions.querySelector('.tr-file[data-path="widget.h"]').dataset.part;
  is(markButton(file, "unseen").getAttribute("aria-pressed"), "true",
     "A file not looked at yet has its question mark pressed");
  TestUtils.click(markButton(patch, "good"));
  await waitForCondition(() => markButton(file, "good").getAttribute("aria-pressed") == "true",
                         "Marking the patch good marks its files good");
  ok(markButton(file, "good").classList.contains("review-mark-inherited"), "as inherited");
  // (A hunk with a card of its own, not folded onto its definition's.)
  const hunk = (definitions.querySelector('.tr-file[data-path="widget.h"] .tr-hunk:not(.tr-hunk-folded)') ??
                doc().querySelector(".tr-hunk:not(.tr-hunk-folded)")).dataset.part;
  TestUtils.click(markButton(hunk, "bad"));
  await waitForCondition(() => markButton(patch, "bad").textContent.includes("1"),
                         "The patch's strip counts a hunk marked bad");
  await waitForCondition(
    () => doc().querySelector(".tr-status-text").textContent.includes("2 marks, kept in this browser"),
    "The review's status says its marks are kept, once they're written");

  // (They're there when the page is loaded again.)
  await loadReview();
  is(markButton(hunk, "bad").getAttribute("aria-pressed"), "true", "The marks are kept");
  is(markButton(file, "good").getAttribute("aria-pressed"), "true", "with their inheritance");

  TestUtils.click(doc().querySelector(".tr-undo"));
  await waitForCondition(() => markButton(hunk, "good").getAttribute("aria-pressed") == "true",
                         "Undo takes the latest mark back");
  TestUtils.click(doc().querySelector(".tr-undo"));
  await waitForCondition(() => markButton(file, "unseen").getAttribute("aria-pressed") == "true",
                         "and then the one before it");
});

add_task(async function test_TryReviewSummary() {
  await removeReview();
  await importPush();
  await loadReview();
  const pane = doc().querySelector("#panel-content #tr-review-pane");
  ok(pane, "The navigation panel has the review's section");
  ok(pane.querySelector(".tr-status-text").textContent.includes("kept in this browser"),
     "which says its marks are kept");
  const cell = (level, state) =>
    pane.querySelector(`.review-summary-cell[data-level="${level}"][data-state="${state}"]`);
  const files = doc().querySelectorAll(".tr-file").length;
  ok(Number(cell("file", "unseen").textContent) > 0, "Its files aren't looked at yet");

  const patch = doc().querySelector(".tr-patch").dataset.part;
  TestUtils.click(markButton(patch, "looking"));
  await waitForCondition(() => cell("patch", "looking").textContent == "1",
                         "The summary counts the patch looked at");
  ok(Number(cell("file", "looking").textContent) > 0, "and its files, by inheritance");
  is(cell("file", "unseen").textContent, "\u00b7", "none of which are left not looked at");

  TestUtils.click(cell("file", "looking"));
  const items = pane.querySelectorAll(".review-summary-list a");
  ok(items.length > 0 && items.length <= 8, "Its cell lists its files, a page at a time");
  TestUtils.click(items[0]);
  await waitForCondition(() => doc().querySelector(".tr-file.tr-flash"),
                         "and its list's items go to their files");

  TestUtils.click(doc().querySelector(".tr-undo"));
  await waitForCondition(() => Number(cell("file", "unseen").textContent) > 0,
                         "Undo puts the summary back");
  ok(files > 0, "(The view has files.)");
});

// (A section's jump picker: its patch's files, classes and functions, by
// section, with their marks.)
add_task(async function test_TryReviewJumps() {
  await removeReview();
  await importPush();
  await loadReview();
  const patch = doc().querySelector(".tr-patch");
  TestUtils.click(markButton(patch.dataset.part, "good"));
  await waitForCondition(() => markButton(patch.dataset.part, "good").getAttribute("aria-pressed") == "true",
                         "The patch is marked good");

  const definitions = patch.querySelector('.tr-section[data-section="definitions"]');
  TestUtils.click(definitions.querySelector(".tr-jump-picker"));
  const menu = doc().querySelector("#tr-jump-menu");
  await waitForCondition(() => menu.style.display == "flex" && menu.querySelector("a"),
                         "A section's jump picker opens under its heading");
  ok(definitions.querySelector(".tr-section-head").contains(menu), "(which has it)");
  const labels = [...menu.querySelectorAll(".context-menu-group-label")].map(label => label.textContent);
  ok(labels[0]?.startsWith("Definitions") && labels[0].includes("this section"),
     "It lists the patch's sections, saying which one it's in");
  const links = [...menu.querySelectorAll("a")];
  ok(links.some(link => link.textContent.includes("widget.h")), "and their files");
  const wobble = links.find(link => link.textContent.includes("Wobble"));
  ok(wobble, "and their classes and functions");
  ok(wobble.textContent.includes("✅"), "with their marks (here, inherited from the patch)");

  const heights = links.map(link => link.getBoundingClientRect().height);
  ok(Math.max(...heights) < Math.min(...heights) * 1.5, "Its items don't wrap");

  TestUtils.click(wobble);
  await waitForCondition(() => doc().querySelector(".tr-def.tr-flash"), "Picking one goes to it");
  isnot(menu.style.display, "flex", "and closes the picker");
});

// (Going to parts, and marking one as being looked at, are history entries,
// whose URLs name the parts.)
add_task(async function test_TryReviewHistory() {
  await removeReview();
  await importPush();
  await loadReview();
  const win = frame.contentWindow;
  const file = doc().querySelector('.tr-file[data-path="widget.h"]');
  ok(file.id, "A file's card has an id");
  const length = win.history.length;
  TestUtils.click(markButton(file.dataset.part, "looking"));
  await waitForCondition(() => win.location.hash == `#${file.id}`,
                         "Marking a part as being looked at puts it in the URL");
  is(win.history.length, length + 1, "as a history entry");

  const definitions = doc().querySelector('.tr-section[data-section="definitions"]');
  TestUtils.click(definitions.querySelector(".tr-jump-picker"));
  const menu = doc().querySelector("#tr-jump-menu");
  await waitForCondition(() => menu.style.display == "flex", "The jump picker opens");
  const wobble = [...menu.querySelectorAll("a")].find(link => link.textContent.includes("Wobble"));
  TestUtils.click(wobble);
  await waitForCondition(() => win.location.hash && win.location.hash != `#${file.id}`,
                         "Picking a part goes to it, and puts it in the URL");
  is(win.history.length, length + 2, "as another entry");
  win.history.back();
  await waitForCondition(() => win.location.hash == `#${file.id}`,
                         "Back returns to the part looked at");
});

// (Its patch's changes' dataflow, by the push's slicing: Widget::Wobble,
// which it adds, and wobbler.cpp's call of it.)
add_task(async function test_TryReviewSlicing() {
  await removeReview();
  await importPush();
  await loadReview();
  const figure = doc().querySelector(".tr-slicing");
  ok(figure, "The patch's group has a diagram of its changes' dataflow");
  await waitForCondition(() => figure.querySelector(".tr-slice-node"), "of its changes' units");
  const nodes = [...figure.querySelectorAll(".tr-slice-node")];
  const wobble = nodes.find(node => node.textContent.includes("Wobble"));
  ok(wobble, "such as the method it adds");
  ok(figure.querySelector(".crash-graph-edge"), "linked by what they share");
  ok(wobble.querySelector('.tr-slice-mark .review-icon[data-mark="unseen"]'),
     "each with its part's mark");

  // (The marks are the review's.)
  const patch = doc().querySelector(".tr-patch").dataset.part;
  TestUtils.click(markButton(patch, "good"));
  await waitForCondition(() => wobble.querySelector(".tr-slice-mark").textContent.includes("✅"),
                         "which change with the review's");
  // (The node's handler keeps the click from following its link to its
  // source.)
  const page = doc();
  TestUtils.click(wobble);
  await waitForCondition(() => doc().querySelector(".tr-def.tr-flash, .tr-file.tr-flash"),
                         "Clicking one goes to its part");
  is(doc(), page, "on the page, rather than to its source");

  // (And a block diagram of the classes its patches change, by roll-ups.)
  const block = doc().querySelector(".tr-block svg");
  ok([...(block?.querySelectorAll("text") ?? [])].some(text => text.textContent.includes("Widget")),
     "The group has a block diagram of the classes it changes");

  ok(!figure.querySelector(".tr-slice-code"), "The diagram leaves out the code at first");
  TestUtils.click(figure.querySelector(".tr-slicing-code"));
  await waitForCondition(() => figure.querySelector(".tr-slice-code .tr-added"),
                         "and shows it when asked to");
});

// (1a2b3c4d5e6f's two patches, "Let widgets shrink" and "Shrink widgets
// twice", don't share a file, a class or a bug, so they're two groups.)
add_task(async function test_TryReviewPatches() {
  await TestUtils.loadPath("/trydelta/try/hg/1a2b3c4d5e6f");
  if (!doc().querySelector("#try-review")) {
    doc().querySelector(".try-import-button").click();
    await waitForCondition(() => doc()?.querySelector("#try-review"),
                           "The push is imported", 500, 240);
  }
  await TestUtils.loadQuery("trydelta", "try-review:1a2b3c4d5e6f");
  await waitForCondition(() => doc().querySelector("#try-review[data-review-ready]"),
                         "The review is loaded");
  is(doc().querySelectorAll(".tr-patch").length, 2, "It has both patches");
  const heads = [...doc().querySelectorAll(".tr-group-head")].map(h => h.textContent);
  is(heads.length, 2, "in two groups");
  ok(heads[0].startsWith("Group 1 of 2 # patch 1"), `each saying its patches (${heads[0]})`);
  // (Its link, after its "Group N of M", faintly shown until it's hovered
  // over; as a patch's is; see test_ReviewAnchors.)
  const groupAnchor = doc().querySelector(".tr-group-head > a.tr-hash");
  is(groupAnchor?.previousElementSibling?.className, "tr-group-n", "with its link after its number");
  is(groupAnchor?.getAttribute("href"), "#tr-group-1", "to the group");

  const link = doc().querySelector(".breadcrumbs .tr-crumb-patch-link");
  is(link?.textContent, "Patch 1 of 2", "The breadcrumbs have the patch scrolled to");
  TestUtils.click(doc().querySelector("#tr-patch-picker"));
  await waitForCondition(() => doc().querySelector("#tr-patch-menu a[data-patch]"),
                         "Its picker lists the patches");
  const labels = [...doc().querySelectorAll("#tr-patch-menu .context-menu-group-label")]
    .map(label => label.textContent);
  is(labels.join(", "), "Bug 2345, Bug 4567", "by their bugs, as they're of two, rather than the review's groups");
  const second = doc().querySelector('#tr-patch-menu a[data-patch="1"]');
  ok(second.textContent.includes("Patch 2: Bug 4567"), "with their summaries");
  TestUtils.click(second);
  await waitForCondition(() => link.textContent == "Patch 2 of 2",
                         "Picking one goes to it, and the breadcrumbs say so");

  // (The view's Then / Now choice, also in the breadcrumbs.)
  const small = doc().querySelector('.breadcrumbs .tr-then-now-small button[data-mode="then"]');
  ok(small, "The breadcrumbs have a copy of the Then / Now choice");
  small.click();
  is(doc().querySelector("#try-review").dataset.thenNow, "then", "which chooses for the view");
  is(doc().querySelector('.tr-head .then-now-modes button[data-mode="then"]').getAttribute("aria-pressed"),
     "true", "as the view's own does");
});

// (A row's blame strip's popup, with the review's notes about its line at
// its top, if any; see try-review.js's `addLineNotes`.)
async function blamePopupNotes(row) {
  const win = frame.contentWindow;
  const strip = row.querySelector(".blame-strip");
  win.BlamePopup.triggerElement = null;
  TestUtils.dispatchMouseEvent("mouseenter", strip);
  const popup = doc().querySelector("#blame-popup");
  await waitForCondition(() => popup.style.display != "none" && win.BlamePopup.popupOwner == strip &&
                         popup.querySelector(".hb-popup"),
                         "Its blame strip's popup is shown");
  return popup.querySelector(".hb-popup > .hb-line-notes");
}

// (A later patch's change of a line: 3579ace13579's first patch adds
// stacked.cpp's Stacked, returning 1, and its second makes it return 2.)
add_task(async function test_TryReviewLaterChanges() {
  await TestUtils.loadPath("/trydelta/try/hg/3579ace13579");
  if (!doc().querySelector("#try-review")) {
    doc().querySelector(".try-import-button").click();
    await waitForCondition(() => doc()?.querySelector("#try-review"),
                           "The push is imported", 500, 240);
  }
  await waitForCondition(() => doc().querySelector("#try-review[data-review-ready]"),
                         "The review is loaded");
  const first = doc().querySelector('#tr-patch-1 .tr-file[data-path="stacked.cpp"]');
  const row = [...(first?.querySelectorAll(".now-code .tr-line.tr-later") ?? [])]
    .find(each => each.textContent.includes("return 1"));
  ok(row, "A line a later patch changes is marked");
  row.querySelector(".tr-text").dispatchEvent(new MouseEvent("mouseover", { bubbles: true }));
  ok(!doc().querySelector(".tr-later-popup"), "Hovering over it shows no popup of its own");
  const notes = await blamePopupNotes(row);
  ok(notes?.textContent.includes("Patch 2") && notes.textContent.includes("return 2"),
     "but its blame strip's popup says which patch changes it, and the line it makes of it, at its top");
  ok(notes.compareDocumentPosition(notes.parentNode.querySelector(".hb-upper")) & Node.DOCUMENT_POSITION_FOLLOWING,
     "above its commits");

  const win = frame.contentWindow;
  const length = win.history.length;
  TestUtils.click(notes.querySelector(".tr-line-note-code"));
  await waitForCondition(() => win.location.hash.length > 1, "Clicking it goes to that patch's hunk");
  ok(doc().querySelector("#tr-patch-2")?.contains(doc().getElementById(win.location.hash.slice(1))),
     "in the later patch");
  is(win.history.length, length + 1, "as a history entry");
  is(doc().querySelector("#blame-popup").style.display, "none", "and closes the popup");

  // (Below the line's hunk, the later patch's change again, linked.)
  const group = row.closest(".tr-hunk").querySelector(".tr-later-group");
  ok(group?.querySelector(".tr-later-head")?.textContent.startsWith("Changed in patch 2"),
     `Its hunk has the later change below it (${group?.textContent})`);
  ok([...group.querySelectorAll(".now-code .tr-line.tr-added")].some(each => each.textContent.includes("return 2")) &&
     [...group.querySelectorAll(".then-code .tr-line.tr-removed")].some(each => each.textContent.includes("return 1")),
     "as that patch changes it");
  ok(group.checkVisibility(), "shown in the view's mode");
  const link = group.querySelector(".tr-later-head a");
  ok(doc().querySelector("#tr-patch-2")?.contains(doc().getElementById(link.getAttribute("href").slice(1))),
     "linked to that patch's hunk");
  const again = [...group.querySelectorAll(".now-code .tr-line")].find(each => each.textContent.includes("return 2"));
  ok(/^1:n:stacked\.cpp:\d+$/.test(again?.dataset.line ?? ""), `whose rows are that patch's lines (${again?.dataset.line})`);

  // (Hovering over the line lights its row in the group, and what it became
  // there, and the other way around.)
  const was = [...group.querySelectorAll(".then-code .tr-line.tr-removed")].find(each => each.textContent.includes("return 1"));
  is(row.dataset.laterLine, was?.dataset.line, "The line names its row in the later patch");
  doc().querySelector("#try-review").dispatchEvent(new MouseEvent("mouseleave"));
  row.querySelector(".tr-text").dispatchEvent(new MouseEvent("mouseover", { bubbles: true }));
  ok(group.classList.contains("tr-group-lit"), "Hovering over the line lights its group");
  ok(was.classList.contains("tr-hover"), "and its row there");
  ok(again.classList.contains("tr-hover"), "and what it became there (the row with its words)");
  ok([...doc().querySelectorAll(`#tr-patch-2 .tr-line[data-line="${CSS.escape(was.dataset.line)}"]`)]
       .some(each => each.classList.contains("tr-hover")),
     "and its row in the later patch's hunk");
  doc().querySelector("#try-review").dispatchEvent(new MouseEvent("mouseleave"));
  was.querySelector(".tr-text").dispatchEvent(new MouseEvent("mouseover", { bubbles: true }));
  ok(row.classList.contains("tr-hover"), "Hovering over its row there lights the line");
  doc().querySelector("#try-review").dispatchEvent(new MouseEvent("mouseleave"));
});

// (A line's rows, by their keys: hovering over one highlights them; see
// try-review.js's `addLineHover`.)
add_task(async function test_TryReviewLineHover() {
  await importPush();
  await loadReview();
  const row = doc().querySelector('.tr-file[data-path="widget.h"] .now-code .tr-line.tr-added[data-line]');
  ok(row, "An added line's row has its key");
  ok(/^0:n:widget\.h:\d+$/.test(row.dataset.line), `of its patch, side, file and line (${row.dataset.line})`);
  const then = doc().querySelector('.tr-file[data-path="widget.h"] .then-code .tr-line.tr-removed[data-line]');
  ok(/^0:o:widget\.h:\d+$/.test(then?.dataset.line ?? ""), "and a removed line's, of the file as it was");
  row.querySelector(".tr-text").dispatchEvent(new MouseEvent("mouseover", { bubbles: true }));
  ok(row.classList.contains("tr-hover"), "Hovering over a line highlights it");
  // (And the rows on its hunk's other side with its words; see
  // try-review.js's `addLineHover`.)
  const counterparts = (row.dataset.pairLines ?? "").split(" ").filter(Boolean);
  const others = [...doc().querySelectorAll(".tr-line.tr-hover")];
  ok(others.every(other => other.dataset.line == row.dataset.line || counterparts.includes(other.dataset.line)),
     "and only its rows, and those with its words");
  doc().querySelector("#try-review").dispatchEvent(new MouseEvent("mouseleave"));
  ok(!doc().querySelector(".tr-line.tr-hover"), "until it's left");
});

// (Definitions' headings stick under their files', so that a class's hunks
// after its members' are plainly still its.)
add_task(async function test_TryReviewStickyDefs() {
  await importPush();
  await loadReview();
  const head = doc().querySelector(".tr-def > .tr-def-head");
  ok(head, "The review has a definition's heading");
  is(frame.contentWindow.getComputedStyle(head).position, "sticky", "which sticks");
  ok(parseFloat(frame.contentDocument.querySelector("#try-review").style.getPropertyValue("--tr-def-head-height")) > 0,
     "measured, for the headings of the definitions in it");
});

// (A line's counterpart on its hunk's other side: a kept line's row there,
// or the rows there with a changed line's words, joined to it across the gap
// when the sides are beside each other; see try-review.js's
// `addLineHover`.)
add_task(async function test_TryReviewPairHover() {
  await importPush();
  await loadReview();
  TestUtils.click(doc().querySelector('.tr-head .then-now-modes button[data-mode="both"]'));
  const file = doc().querySelector('.tr-file[data-path="widget.h"]');
  const added = [...file.querySelectorAll(".now-code .tr-line.tr-added[data-pair-block]")]
    .find(row => row.closest(".then-now").querySelector(
      `.then-code .tr-line.tr-removed[data-pair-block="${row.dataset.pairBlock}"]`));
  ok(added, "An added line's row names its block of changed lines, which removes lines too");
  const pair = added.closest(".then-now");
  ok(added.dataset.pairLines, `It names the removed rows with its words (${added.dataset.pairLines})`);
  added.querySelector(".tr-text").dispatchEvent(new MouseEvent("mouseover", { bubbles: true }));
  const theirs = added.dataset.pairLines.split(" ").map(key =>
    pair.querySelector(`.then-code .tr-line[data-line="${CSS.escape(key)}"]`));
  ok(theirs.length && theirs.every(row => row?.classList.contains("tr-hover")),
     "Hovering over it highlights them");
  ok(![...pair.querySelectorAll(`.tr-line[data-pair-block="${added.dataset.pairBlock}"]`)]
       .some(row => row.classList.contains("tr-hover") && row != added && !theirs.includes(row)),
     "but not the rest of its block");
  ok(pair.querySelector(".tr-ribbon polygon"), "joined to it across the gap");
  doc().querySelector("#try-review").dispatchEvent(new MouseEvent("mouseleave"));
  ok(!pair.querySelector(".tr-ribbon") && !pair.querySelector(".tr-line.tr-hover"), "until it's left");

  const kept = file.querySelector(".now-code .tr-line[data-pair]");
  ok(/^0:o:widget\.h:\d+$/.test(kept?.dataset.pair ?? ""), `A kept line's row names its other row (${kept?.dataset.pair})`);
  kept.querySelector(".tr-text").dispatchEvent(new MouseEvent("mouseover", { bubbles: true }));
  const counterpart = file.querySelector(`.then-code .tr-line[data-line="${CSS.escape(kept.dataset.pair)}"]`);
  ok(counterpart?.classList.contains("tr-hover"), "which is highlighted with it");
  ok(!pair.querySelector(".tr-ribbon"), "without a band");
  doc().querySelector("#try-review").dispatchEvent(new MouseEvent("mouseleave"));

  // (Aligned, each block's sides end together, the shorter one spaced, by the
  // navigation panel's "Align lines" lens.)
  const lens = doc().querySelector(".panel .lens-align");
  ok(lens, "The panel's lenses have Align lines");
  const alignOn = lens.querySelector('button[data-on="true"]');
  const alignOff = lens.querySelector('button[data-on="false"]');
  ok(!alignOn.disabled, "which this mode can use");
  TestUtils.click(alignOn);
  is(alignOn.getAttribute("aria-pressed"), "true", "Its on button is pressed");
  pair.scrollIntoView();
  await waitForCondition(() => "aligned" in pair.dataset, "Its hunk is aligned once it's near the window");
  // (A side's block's last row, or the spacer after it.)
  const bottom = side => {
    const rows = [...pair.querySelectorAll(`:scope > .${side} > [data-pair-block="${added.dataset.pairBlock}"]`)];
    let last = rows.filter(row => !row.classList.contains("tr-other-side")).at(-1) ??
      rows.find(row => row.classList.contains("tr-other-side"));
    if (last?.nextElementSibling?.classList.contains("tr-align-spacer")) {
      last = last.nextElementSibling;
    }
    return last?.getBoundingClientRect().bottom;
  };
  ok(Math.abs(bottom("then-code") - bottom("now-code")) < 2,
     `The block's sides end together (${bottom("then-code")}, ${bottom("now-code")})`);
  TestUtils.click(alignOff);
  ok(!pair.querySelector(".tr-align-spacer") && !("aligned" in pair.dataset), "until it's turned off");
  TestUtils.click(doc().querySelector('.tr-head .then-now-modes button[data-mode="now"]'));
  await waitForCondition(() => alignOn.disabled && alignOff.disabled, "and other modes can't use it");
});

// (Moved lines: f00dfeedbeef's patch moves UseWidget's code (user.cpp) and
// Unpoke's step (unpoke.cpp) to frobbed.cpp's FrobbedSize and Idle, changing
// a few of their words; see the tools' `add_moved_lines`.)
add_task(async function test_TryReviewMovedLines() {
  await TestUtils.loadPath("/trydelta/try/hg/f00dfeedbeef");
  if (!doc().querySelector("#try-review")) {
    doc().querySelector(".try-import-button").click();
    await waitForCondition(() => doc()?.querySelector("#try-review"),
                           "The push is imported", 500, 240);
  }
  await waitForCondition(() => doc().querySelector("#try-review[data-review-ready]"),
                         "The review is loaded");
  // (A line all of whose words are marked has its marks' underlines, but
  // fainter than a partly marked line's; see mozsearch.css's
  // `tr-all-marked`.)
  const whole = doc().querySelector(".tr-line.tr-all-marked mark");
  const partly = doc().querySelector(".tr-line:not(.tr-all-marked) mark");
  ok(whole && partly, "f00dfeedbeef's review has a wholly marked line and a partly marked one");
  {
    const win = frame.contentWindow;
    // (rgba()'s fourth part, or 1 for rgb().)
    const alpha = color => Number(color.match(/^rgba\((?:\s*[\d.]+\s*,){3}\s*([\d.]+)\s*\)$/)?.[1] ?? 1);
    const wholeStyle = win.getComputedStyle(whole);
    const partlyStyle = win.getComputedStyle(partly);
    ok(wholeStyle.textDecorationLine == "underline" &&
       alpha(wholeStyle.textDecorationColor) < 0.75 && alpha(partlyStyle.textDecorationColor) == 1,
       `A wholly marked line's marks are underlined more faintly (${wholeStyle.textDecorationColor}, ${partlyStyle.textDecorationColor})`);
  }
  const file = doc().querySelector('.tr-file[data-path="frobbed.cpp"]');
  const rows = [...(file?.querySelectorAll(".now-code .tr-line") ?? [])];
  const row = text => rows.find(each => each.textContent.includes(text));
  ok(row("FrobTwice(widget)")?.classList.contains("tr-moved"),
     "A line moved from another file is marked");
  ok(row("Widget widget(aSize)")?.classList.contains("tr-moved"),
     "as is one changed a little on the way");
  ok(!row("int FrobbedSize(")?.classList.contains("tr-moved"), "but not a new one");
  // (Unpoke's step's comment, whose tokens the history follows to Idle; but
  // not its call's, whose `aWidget` stays in Unpoke's new call of Idle, and
  // whose rest is too common to follow alone; see the history's
  // `cross_file_min_len`.)
  ok(row("Set widget's state")?.classList.contains("tr-moved"),
     "A line moved from somewhere else is marked too");
  const edited = [...doc().querySelectorAll('.tr-file[data-path="user.cpp"] .now-code .tr-line.tr-added')]
    .find(each => each.textContent.includes("FrobbedSize(3, 2)"));
  ok(edited && !edited.classList.contains("tr-moved"),
     "but not a line edited where it was (UseWidget's new body)");

  const moved = row("FrobTwice(widget)");
  const notes = await blamePopupNotes(moved);
  ok(notes?.textContent.includes("Moved here from user.cpp") &&
     notes.textContent.includes("UseWidget") && notes.textContent.includes("FrobTwice(widget)"),
     `Its blame strip's popup says where it moved from: the file, its definition there, and its code (${notes?.textContent})`);
  const win = frame.contentWindow;
  TestUtils.click(notes.querySelector(".tr-line-note-code"));
  await waitForCondition(() => win.location.hash.length > 1, "Clicking it goes to where it moved from");
  ok(doc().getElementById(win.location.hash.slice(1))?.closest('.tr-file[data-path="user.cpp"]'),
     "user.cpp's hunk");

  // (In Now & Patched, each place's lines again, against what they were.)
  TestUtils.click(doc().querySelector('.tr-head .then-now-modes button[data-mode="both"]'));
  const groups = [...file.querySelectorAll(".tr-moved-group")];
  const heads = groups.map(group => group.querySelector(".tr-moved-head").textContent);
  ok(heads.some(head => head.includes("user.cpp")) && heads.some(head => head.includes("unpoke.cpp")),
     `Now & Patched has the moved lines again against where they moved from, each place's apart (${heads.join(" | ")})`);
  const group = groups.find(each => each.textContent.includes("FrobTwice"));
  ok(group.checkVisibility(), "shown");
  ok([...group.querySelectorAll(".then-code mark.tr-word-removed")].some(mark => mark.textContent == "3") &&
     [...group.querySelectorAll(".now-code mark.tr-word-added")].some(mark => mark.textContent == "aSize"),
     "with their changed words marked against what they were there");
  ok(group.querySelector(".then-code .tr-line.tr-removed .blame-strip[data-hb-ctx]"),
     "and their blame there");

  // (A moved line's rows, here and against what it was, are its rows, and
  // what it was, user.cpp's.)
  const again = [...group.querySelectorAll(".now-code .tr-line")]
    .find(each => each.textContent.includes("FrobTwice(widget)"));
  is(again?.dataset.line, moved.dataset.line, "A moved line's rows have its key");
  again.querySelector(".tr-text").dispatchEvent(new MouseEvent("mouseover", { bubbles: true }));
  ok(moved.classList.contains("tr-hover"), "Hovering over one highlights the other");
  ok(group.classList.contains("tr-group-lit"), "and its move's group");
  const was = [...group.querySelectorAll(".then-code .tr-line")]
    .find(each => each.textContent.includes("FrobTwice(widget)"));
  ok(/^0:o:user\.cpp:\d+$/.test(was?.dataset.line ?? ""), `and what it was, user.cpp's (${was?.dataset.line})`);
  was.querySelector(".tr-text").dispatchEvent(new MouseEvent("mouseover", { bubbles: true }));
  ok(doc().querySelector('.tr-file[data-path="user.cpp"] .then-code .tr-line.tr-hover'),
     "whose row in user.cpp's hunk is highlighted with it");
  // (Hovering over the group's heading lights its hunk's moved lines.)
  doc().querySelector("#try-review").dispatchEvent(new MouseEvent("mouseleave"));
  group.querySelector(".tr-moved-head").dispatchEvent(new MouseEvent("mouseover", { bubbles: true }));
  ok(moved.classList.contains("tr-hover"), "Hovering over the group's heading lights its moved lines");
  doc().querySelector("#try-review").dispatchEvent(new MouseEvent("mouseleave"));

  // (And where they moved from, as they were there: marked, a note in their
  // blame popups of where to, and below their hunk, a link to each place.)
  const user = doc().querySelector('.tr-file[data-path="user.cpp"]');
  const source = [...user.querySelectorAll(":scope .tr-hunk > .then-now .then-code .tr-line.tr-removed")]
    .find(each => each.textContent.includes("FrobTwice(widget)"));
  ok(source?.classList.contains("tr-moved") && source.dataset.movedTo !== undefined,
     "The line where it moved from is marked as moved too");
  const summary = source?.closest(".tr-hunk")?.querySelector(":scope > .tr-moved-to");
  const link = summary?.querySelector("a");
  ok(summary?.textContent.includes("Moved to frobbed.cpp"), `and its hunk says where to (${summary?.textContent})`);
  ok(doc().getElementById(link?.getAttribute("href")?.slice(1) ?? "")?.closest('.tr-file[data-path="frobbed.cpp"]'),
     "linking to frobbed.cpp's hunk");
  // (Its popup's content, for its strip: its block's popup, which a
  // synthetic mouseenter, without the pointer's position, builds but doesn't
  // necessarily show here; see hyperblame.js.)
  const win2 = frame.contentWindow;
  win2.BlamePopup.triggerElement = null;
  TestUtils.dispatchMouseEvent("mouseenter", source.querySelector(".blame-strip"));
  const popup = doc().querySelector("#blame-popup");
  const sourceNotes = () => popup.querySelector(".hb-popup > .hb-line-notes");
  await waitForCondition(() => sourceNotes()?.textContent.includes("Moved to frobbed.cpp"),
                         "Its blame strip's popup says where it moved to", 100, 100);
  ok(sourceNotes()?.textContent.includes("FrobTwice(widget)"), `with its code there (${sourceNotes()?.textContent})`);
  frame.contentWindow.BlamePopup.hide();

  TestUtils.click(doc().querySelector('.tr-head .then-now-modes button[data-mode="now"]'));
  ok(!group.checkVisibility(), "Otherwise, they aren't shown again");
  ok(summary.checkVisibility(), "but where the lines moved to is, in each mode");
});

// (A part of a hunk only removing lines links them in the file before its
// patch, as its parent has it, with their lines in its `#`, which the file's
// page highlights: f00dfeedbeef's user.cpp's UseWidget's old body, which it
// moved to frobbed.cpp; see the tools' `hunk_lines_html`.)
add_task(async function test_TryReviewRemovedLinesLink() {
  await TestUtils.loadPath("/trydelta/try/hg/f00dfeedbeef");
  if (!doc().querySelector("#try-review")) {
    doc().querySelector(".try-import-button").click();
    await waitForCondition(() => doc()?.querySelector("#try-review"),
                           "The push is imported", 500, 240);
  }
  await waitForCondition(() => doc().querySelector("#try-review[data-review-ready]"),
                         "The review is loaded");
  const links = [...doc().querySelectorAll('.tr-file[data-path="user.cpp"] .tr-hunk-lines')];
  const was = links.find(each => each.textContent.startsWith("was lines"));
  const [, first, last] = was?.textContent.match(/^was lines (\d+)\u2013(\d+)/) ?? [];
  const href = was?.getAttribute("href") ?? "";
  ok(first && new RegExp(`^/trydelta/try/hg/f00dfeedbeef/source-parent/[0-9a-f]{40}/user\\.cpp#${first}-${last}$`).test(href),
     `Removed lines link the file before their patch, at them (${was?.textContent}: ${href})`);
  const response = await fetch(href, { cache: "no-store" });
  const reached = new URL(response.url);
  ok(response.ok && /^\/trydelta\/rev\/[0-9a-f]{40}\/user\.cpp$/.test(reached.pathname) &&
     reached.searchParams.get("stack") == "try/hg/f00dfeedbeef",
     `which goes to its parent's file, in the push's context (${response.url})`);
  const text = new DOMParser().parseFromString(await response.text(), "text/html").body.textContent;
  ok(text.includes("FrobTwice(widget)"), "which has the lines the patch removed");
  const now = links.find(each => !each.textContent.startsWith("was"));
  ok(/#\d+(-\d+)?$/.test(now?.getAttribute("href") ?? ""), `and other hunks link their lines (${now?.getAttribute("href")})`);
  const patched = new URL((await fetch(now.getAttribute("href"), { cache: "no-store" })).url);
  isnot(patched.pathname, reached.pathname, "in the patch's own file");
  is((await fetch("/trydelta/try/hg/f00dfeedbeef/source-parent/" + "0".repeat(40) + "/user.cpp", { cache: "no-store" })).status,
     404, "but not a commit which isn't the push's");
});

// (A removed file of more than 30 lines is summed up rather than shown:
// dec0ded0dec0's patch 3 removes gears.cpp, 38 lines, which its patch 2
// copied, unchanged, to gears-inner.cpp and gears-outer.cpp, whose tokens
// the history follows there; and cogs.cpp, 8 lines, which it shows; see the
// tools' `RemovedSummary`.)
add_task(async function test_TryReviewRemovedFileSummary() {
  await TestUtils.loadPath("/trydelta/try/hg/dec0ded0dec0");
  if (!doc().querySelector("#try-review")) {
    doc().querySelector(".try-import-button").click();
    await waitForCondition(() => doc()?.querySelector("#try-review"),
                           "The push is imported", 500, 240);
  }
  await waitForCondition(() => doc().querySelector("#try-review[data-review-ready]"),
                         "The review is loaded");
  const patch = doc().querySelector("#tr-patch-3");
  const gears = patch?.querySelector('.tr-file[data-path="gears.cpp"]');
  const summary = gears?.querySelector(".tr-removed-summary");
  ok(summary, "The removed gears.cpp has a summary");
  ok(gears && !gears.querySelector(".tr-line"), "rather than its lines");
  const text = summary?.textContent.replace(/\s+/g, " ") ?? "";
  ok(text.includes("It had 38 lines"), `which says how many it had (${text})`);
  ok(text.includes("Patch 2 copied it to gears-inner.cpp and gears-outer.cpp, which have all of its lines."),
     `and that patch 2's copies have all of them (${text})`);
  ok(!text.includes("deleted"), "so that none are just deleted");
  const was = [...(summary?.querySelectorAll("a") ?? [])].find(a => a.textContent == "the file as it was");
  const response = await fetch(was?.getAttribute("href") ?? "/nothing", { cache: "no-store" });
  const body = new DOMParser().parseFromString(await response.text(), "text/html").body.textContent;
  ok(response.ok && body.includes("ShiftGears"),
     `Its link goes to the file as it was, before its patch (${response.url})`);
  const cogs = patch?.querySelector('.tr-file[data-path="cogs.cpp"]');
  ok(cogs && !cogs.querySelector(".tr-removed-summary") && cogs.textContent.includes("CogSpacing"),
     "A removed file of 30 lines or fewer is shown, as it was");

  // (Patch 1's cogs.cpp, which patch 3 removes as patch 1 adds it, says so
  // below its lines, rather than showing them again, and its lines' bars
  // are a removal's; see the tools' `LaterGroup::intact`.)
  const added = doc().querySelector('#tr-patch-1 .tr-file[data-path="cogs.cpp"]');
  const removal = added?.querySelector(".tr-later-group.tr-later-removed");
  ok(removal?.textContent.includes("Removed in patch 3 Remove gears.cpp and cogs.cpp as shown above") && !removal.querySelector(".then-now"),
     `Patch 1's cogs.cpp says patch 3 removes its lines as it shows them, by its label (${removal?.textContent})`);
  // (Its label, its summary in full on hover; see the tools' `patch_labels`.)
  const label = removal?.querySelector("q.tr-patch-label");
  ok(label && label.title.length >= label.textContent.length,
     `with patch 3's label, and its summary on hover (${label?.title})`);
  ok(added?.querySelector(".now-code .tr-line.tr-later.tr-later-removed"), "and its lines' bars say so");
  ok(!added?.querySelector(".tr-later-group:not(.tr-later-removed)"), "rather than that it changes them");

  // (Hovering over the group, which has no lines of its own, lights the
  // lines it's of, as hovering over them does; and hovering over one of them
  // still lights the group; see try-review.js's `addLineHover`.)
  const root = doc().querySelector("#try-review");
  const theirs = (removal.dataset.later ?? "").split(" ").filter(Boolean);
  const removed = [...added.querySelectorAll(".now-code .tr-line.tr-later-removed[data-later]")]
    .filter(line => theirs.includes(line.dataset.later));
  ok(removed.length > 0, `The group names its lines (${removal.dataset.later})`);
  root.dispatchEvent(new MouseEvent("mouseleave"));
  removal.querySelector(".tr-later-head").dispatchEvent(new MouseEvent("mouseover", { bubbles: true }));
  ok(removed.every(line => line.classList.contains("tr-hover")),
     `Hovering over the group lights its ${removed.length} lines`);
  ok(![...added.querySelectorAll(".tr-line.tr-hover")].some(line => !theirs.includes(line.dataset.later ?? "")),
     "and only those");
  root.dispatchEvent(new MouseEvent("mouseleave"));
  ok(!removed.some(line => line.classList.contains("tr-hover")), "until the mouse leaves");
  removed[0].querySelector(".tr-text").dispatchEvent(new MouseEvent("mouseover", { bubbles: true }));
  ok(removal.classList.contains("tr-group-lit"), "Hovering over one of the lines lights the group");
  root.dispatchEvent(new MouseEvent("mouseleave"));
});

// (Hunks whose lines are one after the other, with other parts of the page
// between them, link each other: in f00dfeedbeef's new frobbed.cpp,
// FrobbedSize's hunk, with the lines it moved there after its code, and
// Idle's; and hovering over (or focusing) either end lights both; see the
// tools' `continues_html`.)
add_task(async function test_TryReviewContinues() {
  await TestUtils.loadPath("/trydelta/try/hg/f00dfeedbeef");
  if (!doc().querySelector("#try-review")) {
    doc().querySelector(".try-import-button").click();
    await waitForCondition(() => doc()?.querySelector("#try-review"),
                           "The push is imported", 500, 240);
  }
  await waitForCondition(() => doc().querySelector("#try-review[data-review-ready]"),
                         "The review is loaded");
  const file = doc().querySelector('.tr-file[data-path="frobbed.cpp"]');
  const rows = [...(file?.querySelectorAll(".tr-continues") ?? [])];
  const down = rows.find(each => each.textContent.includes("below, in Idle"));
  ok(down, `FrobbedSize's hunk links Idle's, below it (${rows.map(each => each.textContent).join(" | ")})`);
  const target = doc().getElementById(down?.querySelector("a")?.getAttribute("href")?.slice(1) ?? "");
  ok(target?.textContent.includes("void Idle("), "which its link goes to");
  const up = rows.find(each => each != down && each.dataset.continues == down?.dataset.continues);
  ok(up?.textContent.includes("above, in FrobbedSize"), `and Idle's links FrobbedSize's, above it (${up?.textContent})`);
  ok(target?.contains(up), "at its start");
  const background = () => frame.contentWindow.getComputedStyle(up).backgroundColor;
  const unlit = background();
  down.dispatchEvent(new MouseEvent("mouseover", { bubbles: true }));
  ok(down.classList.contains("tr-continues-lit") && up.classList.contains("tr-continues-lit"),
     "Hovering over one end lights both");
  isnot(background(), unlit, "which their color shows");
  down.dispatchEvent(new MouseEvent("mouseout", { bubbles: true }));
  ok(!down.classList.contains("tr-continues-lit") && !up.classList.contains("tr-continues-lit"),
     "until it's left");
  up.querySelector("a").focus();
  ok(down.classList.contains("tr-continues-lit"), "Focusing either's link lights both too");
  up.querySelector("a").blur();
  ok(!down.classList.contains("tr-continues-lit"), "until it's left");
});

// (A hunk's lines around it, which its page has, shown when asked: in
// f00dfeedbeef's user.cpp, UseWidget's new line's hunk shows only its
// definition's line, but the file has two more lines after it; see the
// tools' `expander_html`.)
add_task(async function test_TryReviewExpand() {
  await TestUtils.loadPath("/trydelta/try/hg/f00dfeedbeef");
  if (!doc().querySelector("#try-review")) {
    doc().querySelector(".try-import-button").click();
    await waitForCondition(() => doc()?.querySelector("#try-review"),
                           "The push is imported", 500, 240);
  }
  await waitForCondition(() => doc().querySelector("#try-review[data-review-ready]"),
                         "The review is loaded");
  const hunk = [...doc().querySelectorAll('.tr-file[data-path="user.cpp"] .tr-hunk')]
    .find(each => each.querySelector(".now-code")?.textContent.includes("FrobbedSize(3, 2)"));
  const now = hunk?.querySelector(".now-code");
  const then = hunk?.querySelector(".then-code");
  const button = now?.querySelector('.tr-expand[data-expand="after"] .tr-expand-button');
  ok(button?.textContent.includes("2 more lines"), "A hunk can show the file's lines after it");
  ok(!hunk.querySelector('.tr-expand[data-expand="before"]'),
     "but not before it, which another hunk shows");
  ok(!now.textContent.includes("namespace trydelta"), "which it doesn't at first");
  button.click();
  ok(now.textContent.includes("}  // namespace trydelta") && then.textContent.includes("}  // namespace trydelta"),
     "Asking shows them, on both sides");
  ok(!hunk.querySelector(".tr-expand"), "and the rows asking for them go");
  const row = side => [...side.querySelectorAll(".tr-line[data-line]")]
    .find(each => each.textContent.includes("namespace trydelta"));
  is(row(now)?.dataset.line, "0:n:user.cpp:10", "as the rows of their lines, as patched");
  is(row(then)?.dataset.line, "0:o:user.cpp:13", "and as they were");
  ok(row(now)?.querySelector(".blame-strip[data-hb-ctx]"), "with their blame");
});

// (A review's links stay its push's as new indexes rebase it again: its
// hunks' to their files by the push's own commits, which the web-server's
// `/try/.../source/` route sends to their rebased commits' files, and its
// slicing's page's by the push's name (`push=`); see the tools'
// `hunk_lines_html` and `slicing_url`.)
add_task(async function test_TryReviewDurableLinks() {
  await importPush();
  await loadReview();
  const link = doc().querySelector('.tr-file[data-path="widget.h"] .tr-hunk-lines')?.getAttribute("href");
  ok(link?.startsWith(`/trydelta/try/hg/${PUSH}/source/`) && link.includes("/widget.h#"),
     `A hunk's heading links to its file by the push's own commit (${link})`);
  const response = await fetch(link, { cache: "no-store" });
  const reached = new URL(response.url);
  ok(response.ok && /^\/trydelta\/rev\/[0-9a-f]{40}\/widget\.h$/.test(reached.pathname) &&
     reached.searchParams.get("stack") == `try/hg/${PUSH}`,
     `which goes to its rebased commit's file (${response.url})`);
  is((await fetch(`/trydelta/try/hg/${PUSH}/source/${"0".repeat(40)}/widget.h`, { cache: "no-store" })).status,
     404, "but not a commit which isn't the push's");

  const slicing = doc().querySelector(".tr-slicing a")?.getAttribute("href");
  ok(slicing?.endsWith(`&push=${PUSH}`), `The slicing's page is in the push's context by its name (${slicing})`);
  await TestUtils.loadPath(slicing);
  ok(doc().querySelector(".query-try-context"), "which the page is");
  is(doc().querySelector('#search-box input[name="push"]')?.value, PUSH,
     "and searching again stays in it, by the push's name");
  is((await fetch("/trydelta/query/default?q=Widget&push=fedcbafedcba", { cache: "no-store" })).status, 404,
     "A push which isn't imported has no context");
});

add_task(async function test_TryReviewFacets() {
  await importPush();
  await loadReview();
  const box = doc().querySelector("#panel-content .facet-box");
  ok(box?.textContent.includes("Section"), "The navigation panel's facets have the sections");
});

add_task(async function test_TryReviewNotImported() {
  await TestUtils.loadQuery("trydelta", "try-review:fedcbafedcba");
  ok(doc().body.textContent.includes("isn't imported"),
     "A push that isn't imported says so");
});

// (A patch's renames say where it left the old name: 0ddba11c0ffe's first
// patch renames gadget.h's FrobTwice to FrobDouble, leaving it in a comment
// in user.cpp's UseWidget, which its second patch renames too; the tree
// still has both of its instances.)
add_task(async function test_TryReviewRenameLeftovers() {
  await TestUtils.loadPath("/trydelta/try/hg/0ddba11c0ffe");
  if (!doc().querySelector("#try-review")) {
    doc().querySelector(".try-import-button").click();
    await waitForCondition(() => doc()?.querySelector("#try-review"),
                           "The push is imported", 500, 240);
  }
  await waitForCondition(() => doc().querySelector("#try-review[data-review-ready]"),
                         "The review is loaded");
  const renames = doc().querySelector("#tr-patch-1 .tr-patch-evolutions");
  const text = renames?.textContent ?? "";
  ok(text.includes("Renamed FrobTwice to FrobDouble"), `The first patch's renames say so (${text})`);
  ok(text.includes("1 left after this patch, none after its stack"),
     "with how many it left, and its stack (by the try push's own history)");
  const left = renames?.querySelector(".tr-leftovers");
  ok(left?.textContent.startsWith("1 instance left after this patch. Found: user.cpp:9 (comment in trydelta::UseWidget)."),
     `and where (${left?.textContent})`);
  const query = left?.querySelector("a.tr-leftovers-query");
  ok(/^\/trydelta\/query\/default\?q=leftovers%3AFrobTwice%20renamed-in%3A[0-9a-f]{40}%20left-at%3A[0-9a-f]{40}%20stack%3A[0-9a-f]{12}%2C[0-9a-f]{12}$/.test(query?.getAttribute("href") ?? ""),
     `its count linked to the query listing them, with the stack's commits (${query?.getAttribute("href")})`);
  const place = left?.querySelector("a:not(.tr-leftovers-query)");
  ok(/^\/trydelta\/try\/hg\/0ddba11c0ffe\/source\/[0-9a-f]{40}\/user\.cpp#9$/.test(place?.getAttribute("href") ?? ""),
     `linked to its line as of the patch (${place?.getAttribute("href")})`);
  ok(!doc().querySelector("#tr-patch-2 .tr-patch-evolutions ul"), "The second patch renames no symbols");

  // (Its query lists them as search results, with a Stack facet of whether
  // they're in files the stack touched: user.cpp, which its first patch
  // changed.)
  await TestUtils.loadPath(query.getAttribute("href"));
  const note = doc().querySelector(".leftovers-note")?.textContent ?? "";
  ok(note.includes("1 found, in 1 file (1 in files touched by the stack)"),
     `The query's note says how many are in the stack's files (${note})`);
  ok(doc().querySelector('a[href*="/user.cpp#9"]'), "Its results have the line");
  const stack = doc().querySelector('.facet[data-facet="stack"]');
  ok(stack?.querySelector('.facet-value[data-value="touched"]')?.textContent.includes("Files the stack touched"),
     `Its Stack facet has them in the stack's files (${stack?.textContent})`);
  ok(stack && !stack.querySelector('.facet-value[data-value="untouched"]'), "and none in others");
});

// (A patch's hunks which only rename can be hidden: 0ddba11c0ffe's first
// patch's gadget.h hunk only renames FrobTwice to FrobDouble, but its
// user.cpp hunk adds a comment too; its second patch's only hunk renames
// FrobTwice in that comment.)
add_task(async function test_TryReviewRenameOnlyHunks() {
  await TestUtils.loadPath("/trydelta/try/hg/0ddba11c0ffe");
  if (!doc().querySelector("#try-review")) {
    doc().querySelector(".try-import-button").click();
    await waitForCondition(() => doc()?.querySelector("#try-review"),
                           "The push is imported", 500, 240);
  }
  await waitForCondition(() => doc().querySelector("#try-review[data-review-ready]"),
                         "The review is loaded");
  const patch = doc().querySelector("#tr-patch-1");
  const only = patch.querySelector(".tr-renames-only");
  const text = only?.textContent ?? "";
  ok(text.includes("1 of its 2 hunks only renames (whitespace aside), in 1 file: FrobTwice to FrobDouble."),
     `The first patch says which of its hunks only rename (${text})`);
  ok(text.includes("None of FrobTwice is left in the code of its file right after this patch."),
     `and that their file has none of the old name left in its code (${text})`);
  const gadget = patch.querySelector('.tr-file[data-path="gadget.h"]');
  const user = patch.querySelector('.tr-file[data-path="user.cpp"]');
  const note = gadget?.querySelector(".tr-renames-file")?.textContent ?? "";
  ok(note.startsWith("Its hunk here only renames (whitespace aside): FrobTwice to FrobDouble. None of FrobTwice is left in its code"),
     `The file says so too (${note})`);
  ok(!user?.querySelector(".tr-renames-file"), "but not the one whose hunk has other changes");

  const facet = doc().querySelector('.facet[data-facet="rename"]');
  ok(facet?.hasAttribute("data-parts") && !facet.hasAttribute("data-toggles"),
     "The navigation panel's facets have the rename-only hunks, as the other facets are, not checkboxes");
  const kind = facet?.querySelector('.facet-value[data-value="name"]');
  const value = facet?.querySelector('.facet-value[data-value="name/FrobTwice>FrobDouble"]');
  is(value?.querySelector(".facet-count")?.textContent, "2", "by rename, counting hunks (both patches')");
  ok(kind?.textContent.includes("Other names"), "under their kind");
  ok([kind, value].every(button => button.getAttribute("aria-pressed") == "false" &&
                                   !button.classList.contains("facet-excluded")),
     "neither of them selected (highlighted) or left out at first");

  const second = doc().querySelector("#tr-patch-2");
  const secondText = second.querySelector(".tr-renames-only")?.textContent ?? "";
  ok(secondText.includes("Its hunk only renames (whitespace aside), in 1 file: FrobTwice to FrobDouble."),
     `The second patch's hunk only renames too, by the first patch's rename (${secondText})`);

  const button = only?.querySelector(".tr-renames-toggle");
  ok(button && !button.hidden, "The patch has a button hiding them");
  is(button?.textContent, "Hide this hunk (and 1 more hunk in patch 2)", "which says it hides the second patch's too, in hunks");
  TestUtils.click(button);
  ok(gadget.hidden, "which hides the file whose only hunk only renames");
  ok(!user.hidden, "but not the one whose hunk has other changes");
  ok(second.hidden, "and the second patch, whose only hunk only renames");
  ok(kind.classList.contains("facet-excluded") && value.classList.contains("facet-excluded"),
     "and leaves the rename's kind out in the facet, as it's all of its renames");
  is(button.textContent, "Show this hunk (and 1 more hunk in patch 2)", "and then shows them again");

  // (Going to a hidden hunk shows it, with a note before it, until the page
  // goes elsewhere.)
  const hunk = gadget.querySelector(".tr-hunk");
  doc().defaultView.location.hash = `#${hunk.id}`;
  await waitForCondition(() => !gadget.hidden && !hunk.hidden, "Going to a hidden hunk shows it");
  const revealNote = doc().querySelector(".tr-reveal-note");
  ok(revealNote?.textContent.startsWith("This hunk only renames, which the navigation panel's Rename-only hunks filter hides, but it's shown as you went to it."),
     `with a note saying why (${revealNote?.textContent})`);
  is(revealNote?.nextElementSibling, hunk, "just before it");
  doc().defaultView.location.hash = `#${user.querySelector(".tr-hunk").id}`;
  await waitForCondition(() => gadget.hidden, "Going elsewhere hides it again");
  ok(!revealNote.isConnected, "and removes the note");
  TestUtils.click(button);
  ok(!gadget.hidden && !second.hidden &&
     ![kind, value].some(button => button.classList.contains("facet-excluded")), "which it does");

  // (The facet's values work as the other facets' do: a click shows only
  // their hunks, a shift-click leaves them out.)
  TestUtils.click(kind, { bubbles: true });
  ok(!gadget.hidden && user.hidden && second.hidden == false,
     "A click of the facet's kind of renames shows only their hunks");
  is(kind.getAttribute("aria-pressed"), "true", "and selects it");
  TestUtils.click(kind, { bubbles: true });
  ok(!gadget.hidden && !user.hidden && kind.getAttribute("aria-pressed") == "false", "and another shows all again");
  TestUtils.click(kind, { bubbles: true, shiftKey: true });
  ok(gadget.hidden && !user.hidden, "A shift-click leaves them out");
  ok(value.classList.contains("facet-excluded"), "with the renames in it");
  is(button.textContent, "Show this hunk (and 1 more hunk in patch 2)", "which the button says");
  TestUtils.click(button);
  ok(!gadget.hidden && !kind.classList.contains("facet-excluded"),
     "and showing them shows the kind again");
});

// (A review loaded with facets in its URL, which facets.js applies before
// try-review.js runs, is as choosing them makes it: what has only hunks they
// hide is hidden too, not left as headings without hunks.)
add_task(async function test_TryReviewFacetsFromURL() {
  const path = "/trydelta/try/hg/0ddba11c0ffe?-facet-rename=name";
  await TestUtils.loadPath(path);
  if (!doc().querySelector("#try-review")) {
    doc().querySelector(".try-import-button").click();
    await waitForCondition(() => doc()?.querySelector("#try-review"),
                           "The push is imported", 500, 240);
    await TestUtils.loadPath(path);
  }
  await waitForCondition(() => doc().querySelector("#try-review[data-review-ready]"),
                         "The review is loaded");
  const kind = doc().querySelector('.facet[data-facet="rename"] .facet-value[data-value="name"]');
  ok(kind?.classList.contains("facet-excluded"), "The URL's facets leave the rename-only hunks out");
  const patch = doc().querySelector("#tr-patch-1");
  const gadget = patch.querySelector('.tr-file[data-path="gadget.h"]');
  ok(gadget.hidden, "which hides the file whose only hunk only renames");
  ok(!patch.querySelector('.tr-file[data-path="user.cpp"]').hidden,
     "but not the one whose hunk has other changes");
  ok(doc().querySelector("#tr-patch-2").hidden, "and the second patch, whose only hunk only renames");
  is(patch.querySelector(".tr-renames-toggle")?.textContent,
     "Show this hunk (and 1 more hunk in patch 2)", "and the patch's button says it shows them");
});
