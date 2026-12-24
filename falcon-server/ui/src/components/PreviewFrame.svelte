<script lang="ts">
  // One frame cut out of a preview sheet, above the point of the timeline it
  // belongs to. Placed by SVG attributes, as the CSP allows no style
  // attribute.
  import { type ImageSource, imageSource, stillPath } from "../lib/images";
  import type { PreviewTile } from "../lib/timeline";

  let {
    tile,
    caption,
    centre,
    width,
  }: { tile: PreviewTile | null; caption: string; centre: number; width: number } = $props();

  const CAPTION = 20;
  const across = $derived(tile?.preview.tiles.width ?? 80);
  const down = $derived(tile?.preview.tiles.height ?? 0);
  const left = $derived(Math.min(Math.max(0, centre - across / 2), Math.max(0, width - across)));
  const id = $derived(tile?.preview.id);
  const rows = $derived(
    tile ? Math.ceil(tile.preview.tiles.offsets_ms.length / tile.preview.tiles.columns) : 0,
  );
  const columns = $derived(
    tile ? Math.min(tile.preview.tiles.columns, tile.preview.tiles.offsets_ms.length) : 0,
  );

  let sheet = $state.raw<ImageSource | null>(null);
  $effect(() => {
    if (id === undefined) return;
    let current = true;
    let loaded: ImageSource | null = null;
    imageSource(stillPath(id)).then(
      (source) => {
        loaded = source;
        if (current) sheet = source;
        else source.release();
      },
      // The time alone is shown then.
      () => {},
    );
    return () => {
      current = false;
      sheet = null;
      loaded?.release();
    };
  });
</script>

<svg {width} height={down + CAPTION} viewBox="0 0 {width} {down + CAPTION}">
  {#if tile !== null && sheet !== null}
    <svg x={left} width={across} height={down}>
      <image
        href={sheet.url}
        x={-tile.column * across}
        y={-tile.row * down}
        width={columns * across}
        height={rows * down}
        preserveAspectRatio="none"
      />
    </svg>
  {/if}
  <rect x={left} y={down} width={across} height={CAPTION} fill="#1a2027" />
  <text x={left + across / 2} y={down + 14} text-anchor="middle" fill="#d7dde3" font-size="12">
    {caption}
  </text>
</svg>
