// Blob URLs (see tools/languages/semantic_mappings/blob_urls_js.toml): a
// class making one and revoking it, which a wut diagram split by owners
// (`wut-split:owner`) pairs, and a function making one which nothing revokes.

export class Thumbnail {
  show(blob) {
    this.url = URL.createObjectURL(blob);
  }

  hide() {
    URL.revokeObjectURL(this.url);
  }
}

export function leakedURL(blob) {
  return URL.createObjectURL(blob);
}
