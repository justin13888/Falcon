---
title: "Live view and playback"
status: draft
---

Video is served as HLS over HTTP, live and recorded. There is no WebRTC and no
RTSP restream.

## Live

- A camera has a stream per source: the **substream**, shown by default, and
  the **main** stream when asked for. The main stream is prepared only while
  somebody watches it.
- Live view is made in memory and never touches the disk.
- Low-Latency HLS is on by default, about 1.5 s behind the camera. Measured
  from camera to screen in a headless browser, with a simulated camera on the
  same machine, 95% of frames came within 1.6 s. A real camera adds its own
  delay.
- `llhls = false` on a camera serves plain HLS, several seconds behind.

H.265 is recorded and streamed as it is. Whether it plays is up to the browser.

## Watch from another player

`GET /api/cameras/{id}/live` answers a `master_url` for any HLS player. The
URL carries a token that opens that one camera for 10 minutes;
`POST /api/cameras/{id}/stream-token` renews it. A token cannot be revoked
before it expires.

## Playback

`GET /api/cameras/{id}/timeline` lists what footage there is, its gaps, and a
playlist URL. A playlist covers at most 6 hours, and gaps are left out of it.

## Talk-back

`POST /api/cameras/{id}/talk` plays up to 30 seconds of sound through a
camera's speaker, over ONVIF. It is off until `talkback_enabled` is set on the
camera, and **has only been tried on a fake camera**.

```bash
ffmpeg -i hello.m4a -ac 1 -ar 8000 -c:a pcm_s16le hello.wav
curl -X POST -H "Authorization: Bearer $TOKEN" -H 'Content-Type: audio/wav' \
  --data-binary @hello.wav "$FALCON/api/cameras/$CAMERA/talk"
```

The answer comes once the sound has played. What was said is not stored; who
spoke, and when, is in the audit log.

In the web app, press and hold **Hold to talk** on the camera's page, speak,
and let go to send. It is there for operators once the camera's talk-back
setting is on. A recording not yet sent is thrown away when you go to another
tab, window or app, also when you talk without holding the button. Browsers
give a microphone only to a page opened over HTTPS, and a proxy that sends a
`Permissions-Policy` must allow `microphone=(self)`. Its tests use Chromium
and a fake microphone: Safari, Firefox and real phones are untried.

## The web app

At `/ui`, for a browser or installed as an app: live view, review, search,
playback, export, alerts and administration. It uses only the public API.
There are no native apps. `server.enable_ui = false` turns it off.
