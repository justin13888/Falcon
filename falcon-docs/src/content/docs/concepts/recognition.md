---
title: "Faces, plates, search and descriptions"
status: draft
---

Optional steps after [object detection](analysis.md). Each needs
[models](../reference/models.md) you install yourself. **Treat every result as
a hint, never as evidence.** All of it is personal data in many places: check
the law where you are.

| | Default | Extra memory | Measured |
| --- | --- | --- | --- |
| Faces | on once its models are installed | | not on real cameras |
| Licence plates | off | | 95% of counted reads right, on 444 labelled still photos |
| Event search | off | up to 800 MB | not on real footage |
| Event descriptions | off, **experimental** | up to 680 MB | 22 of 24 photos right; 10 of 24 when made dark and small |

Plates, search and descriptions each use at most a quarter of one core.

## Faces

Each tracked person whose face is seen gets one **sighting**:

| Label | When |
| --- | --- |
| `known` | 3 usable frames named the same person |
| `unknown` | 3 usable frames were like nobody enrolled |
| `cant_tell` | anything else |

If wrong names appear, raise `match_margin`, `min_sharpness` or
`match_frames` under [`[face]`](../reference/configuration.md#face).

**Enroll somebody** on the web app's Faces page, from 1 to 10 sharp, frontal
photos of them alone. Only numbers computed from the photos are stored, never the
photos.

**From a camera**: with `face.memory_enabled`, **off by default**, Falcon keeps
the best view of each unrecognised person for 7 days, encrypted, so an admin
can enroll them from it. These people never agreed to it.

## Licence plates

With `plates.enabled`, the plates of tracked cars, trucks and buses are read. A
plate is a detection labelled `license_plate`. It is deleted with its footage,
and events and alerts say only that one was read.

It must be readable in the **analysed** stream. One line of Latin letters and
digits is read; `O` and `0` are often confused.

## Event search

With `search.enabled`, `GET /api/search?query=a person with a red umbrella`
finds events by their thumbnails.

- English only, about 75 words.
- There is always a best match, even when nothing fits. The score ranks one
  search's results and means nothing by itself.
- The model's authors consider surveillance out of its scope, and its results
  differ between groups of people.

## Event descriptions

With `descriptions.enabled`, a small model on this server writes a sentence
about each review item, from its thumbnail alone. It is often wrong about
details. It arrives seconds to hours after the event, raises no alert and is
not searched.
