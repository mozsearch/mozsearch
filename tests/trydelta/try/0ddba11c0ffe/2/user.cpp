#include "gadget.h"
#include "widget.h"

namespace trydelta {

int UseWidget() {
  Widget widget(3);
  widget.Frob(2);
  // FrobDouble it, gadget-style.
  FrobDouble(widget);
  return widget.Size();
}

}  // namespace trydelta
