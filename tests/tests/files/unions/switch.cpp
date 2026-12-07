// The code handling an IPDL union's variants (see
// tools/languages/semantic_mappings/ipdl_unions_cpp.toml), with a stand-in for
// the class IPDL generates for a union (its `Type`'s `T<variant>`s, and
// `type()`): a `switch`'s `case`s, falling through for two variants, and the
// rest of a function after a guard, whose calls are the variants' (their
// enumerators' callees, both's for the fallthrough's).

namespace mozilla {
namespace _unions {

class Op {
 public:
  enum Type { T__None, TSetAttrs, TGetAttrs, TRemove, T__Last };
  Type type() const { return mType; }

 private:
  Type mType = T__None;
};

void SetAttrs() {}
void GetOrRemove() {}
void Unknown() {}

void Handle(const Op& aOp) {
  switch (aOp.type()) {
    case Op::TSetAttrs:
      SetAttrs();
      break;
    case Op::TGetAttrs:
    case Op::TRemove:
      GetOrRemove();
      break;
    default:
      Unknown();
  }
}

bool Guard(const Op& aOp) {
  if (aOp.type() != Op::TSetAttrs) {
    return false;
  }
  SetAttrs();
  return true;
}

}  // namespace _unions
}  // namespace mozilla
