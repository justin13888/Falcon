// Ambient types for the vendored, classic-script hls.js build (window.Hls).
// Only the sliver of API the frontend touches is typed; the vendored file is
// the SHA-256-pinned dist build, not an npm package with bundled types
// (docs/server/ops-ui.md, vendored-asset discipline).

interface HlsPlayer {
  loadSource(src: string): void;
  attachMedia(video: HTMLVideoElement): void;
  destroy(): void;
}

interface HlsStatic {
  isSupported(): boolean;
  new (config?: { liveDurationInfinity?: boolean }): HlsPlayer;
}

interface Window {
  Hls?: HlsStatic;
}
