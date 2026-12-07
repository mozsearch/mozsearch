/* An actor pair's message and a custom DOM event (see
   tools/languages/semantic_mappings/js_messages.toml): an overlay's
   download dispatches "Test:Download", which the child handles by sending
   "Test:DownloadSnapshot", which the parent handles by downloading.  The
   child's handleEvent multiplexes "Test:Cancel" too, whose case's call is
   that event's, not "Test:Download"'s (see cmd_traverse.rs's
   `case_callees`), and which a diagram of the calls to handleEvent has, but
   not one of the calls to requestDownload (its "receives"). */

export const TestSnapshotUtils = {
  download(region) {
    return region;
  },
};

export class TestOverlay {
  downloadRegion(window) {
    window.dispatchEvent(new window.CustomEvent("Test:Download", { bubbles: true, detail: {} }));
  }

  cancel(window) {
    window.dispatchEvent(new window.CustomEvent("Test:Cancel", { bubbles: true }));
  }
}

export class TestSnapshotChild extends JSWindowActorChild {
  handleEvent(event) {
    switch (event.type) {
      case "Test:Download":
        this.requestDownload(event.detail);
        break;
      case "Test:Cancel":
        this.requestCancel();
        break;
    }
  }

  requestDownload(region) {
    this.sendAsyncMessage("Test:DownloadSnapshot", { region });
  }

  requestCancel() {
    this.sendAsyncMessage("Test:CancelSnapshot", {});
  }
}

export class TestSnapshotParent extends JSWindowActorParent {
  receiveMessage(message) {
    switch (message.name) {
      case "Test:DownloadSnapshot":
        return TestSnapshotUtils.download(message.data.region);
    }
    return null;
  }
}
