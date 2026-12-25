---
title: "Camera reports"
status: draft
---

[Tested cameras](../cameras/tested.md) lists cameras that somebody ran
`falcon camera doctor` on. Everything in it comes from such a
[report](../reference/camera-report-v2.md), never from a datasheet.

## Submit a report

1. Test the camera:

   ```bash
   falcon camera doctor --url rtsp://… --sub-url rtsp://… \
     --user admin --password-env CAM_PW --output report.json
   ```

2. Run `falcon camera verify report.json`.
3. **Read the report before you publish it.** Addresses and credentials are
   removed for you, but check for host names and anything else about your site.
4. Open a pull request that adds one row to `docs/cameras/tested.md`, with the
   whole report in its description. Or open a camera report issue, and a
   maintainer adds the row.

Describe quirks and needed settings in the pull request. The table holds only
what the report says.

## The serial number

A report has a hash of it, so that two reports on one camera can be told
apart from two cameras. **Somebody who already knows the serial number can
confirm it.** Do not submit a report where that matters.

## Reviewing

- `falcon camera verify` accepts the report.
- The row matches it, and lists every warning and failure under Codes.
- ONVIF answered: without it nothing proves the make and model.
- Nothing identifies the site.

Reviewers do not test the hardware. A determined person can fake a report;
the checks and the pull request only make that more work than testing a
camera.
