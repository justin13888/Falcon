<script lang="ts">
  import type { Schemas } from "../lib/api";

  let { state }: { state: Schemas["CameraState"] } = $props();

  const tone = $derived(
    state === "healthy" ? "ok" : state === "connecting" || state === "degraded" ? "warn" : "bad",
  );
</script>

<span class="tag {tone}">{state}</span>
