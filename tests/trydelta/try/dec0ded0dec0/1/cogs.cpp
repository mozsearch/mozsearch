// Cogs: a small file, which a later patch removes, and whose removal its
// review shows as it is.

int CogCount(int aGears) { return aGears * 2; }

int CogSpacing(int aCogs, int aWidth) {
  return aCogs ? aWidth / aCogs : 0;
}
