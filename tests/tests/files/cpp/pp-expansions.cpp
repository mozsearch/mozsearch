// Macros defined differently in debug builds (tests/build-c.sh defines DEBUG
// but in the -opt platforms), whose expansions call functions only there, for
// the query language's `ifndef:` and `ifdef:` (see the tools' `SearchResult`'s
// `ppx`): with `ifndef:DEBUG`, `pp_report_failure`'s and `pp_crash`'s uses in
// `PP_ASSERT`'s expansion are left out, but not `pp_crash`'s in
// `PP_RELEASE_ASSERT`'s, and `PP_ASSERT`'s uses are its other definition's.

void pp_report_failure(const char* aExpr);
void pp_crash();

#ifdef DEBUG
#  define PP_ASSERT(expr)         \
    do {                          \
      if (!(expr)) {              \
        pp_report_failure(#expr); \
        pp_crash();               \
      }                           \
    } while (false)
#else
#  define PP_ASSERT(expr) \
    do {                  \
    } while (false)
#endif

#define PP_RELEASE_ASSERT(expr) \
  do {                          \
    if (!(expr)) {              \
      pp_crash();               \
    }                           \
  } while (false)

void pp_expansions_user(int aValue) {
  PP_ASSERT(aValue > 0);
  PP_RELEASE_ASSERT(aValue < 100);
}
