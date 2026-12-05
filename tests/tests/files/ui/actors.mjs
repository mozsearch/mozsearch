/* An actor pair's message and a custom DOM event (see
   tools/languages/semantic_mappings/js_messages.toml): an overlay's
   download dispatches "Test:Download", which the child handles by sending
   "Test:DownloadSnapshot", which the parent handles by downloading. */

export const TestSnapshotUtils = {
  download(region) {
    return region;
  },
};

export class TestOverlay {
  downloadRegion(window) {
    window.dispatchEvent(new window.CustomEvent("Test:Download", { bubbles: true, detail: {} }));
  }
}

export class TestSnapshotChild extends JSWindowActorChild {
  handleEvent(event) {
    switch (event.type) {
      case "Test:Download":
        this.requestDownload(event.detail);
        break;
    }
  }

  requestDownload(region) {
    this.sendAsyncMessage("Test:DownloadSnapshot", { region });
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
