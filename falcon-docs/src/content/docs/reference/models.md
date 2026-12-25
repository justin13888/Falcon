---
title: "Models"
status: draft
---

Analysis runs ONNX models from local files. The server never downloads one:

```bash
falcon models fetch                                      # what the image ships
falcon models fetch --model scrfd-500m --model arcface-mbf
```

Each download is checked against a digest built into Falcon. Files go to
`models/`, or `--dir`. Restart the server afterwards.

| For | Names | License | In the image |
| --- | --- | --- | --- |
| Objects | `yolo11n` | AGPL-3.0 | yes |
| Faces | `scrfd-500m`, `arcface-mbf` | **non-commercial research only** | no |
| Licence plates | `plate-detector`, `plate-reader` | MIT | no |
| Event search | `clip-image`, `clip-text`, `clip-vocabulary` (300 MB) | MIT | no |
| Event descriptions | `smolvlm-vision`, `smolvlm-embeddings`, `smolvlm-decoder`, `smolvlm-vocabulary` (261 MB) | Apache-2.0 | no |
| Sounds | YAMNet, which [you convert yourself](../concepts/analysis.md#sounds) | Apache-2.0 | no |

- **A missing model** turns its feature off, with a warning in the log.
- **A model that does not match its `*_sha256` setting** stops the server. Set
  the digests in production.

## In a container

The image has the object detector in `/app/models`. To keep other models, mount
a volume there. **The volume hides the detector**, and without it object
detection is off, so fetch it into the volume as well:

```bash
falcon models fetch --dir /app/models                    # the object detector
falcon models fetch --dir /app/models --model scrfd-500m --model arcface-mbf
```

The faster 8-bit object detector is
[not published yet](https://github.com/justin13888/Falcon/issues/116).
