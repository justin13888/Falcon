// Ambient types for the vendored, classic-script hls.js build (window.Hls).
// Only the sliver of API the frontend touches is typed; the vendored file is
// the SHA-256-pinned dist build, not an npm package with bundled types
// (docs/server/ops-ui.md, vendored-asset discipline).

interface HlsConfig {
  liveDurationInfinity?: boolean;
  lowLatencyMode?: boolean;
  maxLiveSyncPlaybackRate?: number;
  startPosition?: number;
  xhrSetup?: (xhr: XMLHttpRequest, url: string) => void;
}

interface HlsPlayer {
  loadSource(url: string): void;
  attachMedia(media: HTMLMediaElement): void;
  destroy(): void;
  on(event: string, listener: (event: string, data: { fatal: boolean }) => void): void;
}

interface HlsStatic {
  isSupported(): boolean;
  readonly Events: { readonly ERROR: string };
  new (config?: HlsConfig): HlsPlayer;
}

interface Window {
  Hls?: HlsStatic;
}
