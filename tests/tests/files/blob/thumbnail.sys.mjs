// Blob URLs (see tools/languages/semantic_mappings/blob_urls_js.toml): a
// class making one and revoking it, which a wut diagram split by owners
// (`wut-split:owner`) pairs, and a function making one which nothing revokes
// (but its callers, which it returns it to).  And the class's image's blob
// URL, its `src`, revoked once the image loads.

export class Thumbnail {
  show(blob) {
    this.url = URL.createObjectURL(blob);
  }

  hide() {
    URL.revokeObjectURL(this.url);
  }

  showIcon(img, blob) {
    const iconURL = URL.createObjectURL(blob);
    img.src = iconURL;
    img.addEventListener("load", () => URL.revokeObjectURL(iconURL), { once: true });
  }
}

export function leakedURL(blob) {
  return URL.createObjectURL(blob);
}
