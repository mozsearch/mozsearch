"use strict";

// A type's context menu offers its fields and functions' parameters (see
// crossref's `field-type-uses` and `param-type-uses`), with their counts:
// big_cpp.cpp's `std::shared_ptr<Human> mOwner` and `meet(Human& human)`.
function findRow(menu, prefix) {
  return [...menu.querySelectorAll(".contextmenu-row")]
    .find(row => row.textContent.startsWith(prefix)) ?? null;
}

add_task(async function test_TypeSearchContextMenu() {
  await TestUtils.loadPath("/tests/source/big_cpp.cpp");
  const doc = frame.contentDocument;
  const human = doc.querySelector(`span[data-symbols="T_outerNS::Human"]`);
  ok(human, "big_cpp.cpp has a Human token");
  TestUtils.click(human);

  const menu = doc.querySelector("#context-menu");
  await waitForShown(menu, "Context menu is shown for the type");

  const fields = findRow(menu, "Fields of type ");
  ok(fields, "The menu offers the type's fields");
  is(fields?.textContent, "Fields of type outerNS::Human (1)", "with their count");
  const params = findRow(menu, "Functions taking ");
  ok(params, "and the functions taking it");
  is(params?.textContent, "Functions taking outerNS::Human (1)", "with their count");

  const loadPromise = TestUtils.waitForLoad();
  TestUtils.click(params.querySelector(".contextmenu-link"));
  await loadPromise;
  is(frame.contentDocument.querySelector("#query").value, "param-type-sym:T_outerNS::Human",
     "Its search is of the type's symbol");
  ok(frame.contentDocument.body.textContent.includes("meet(Human& human)"),
     "and lists the function taking a Human");
});
