-- Low-latency HLS becomes the default (adr/0068). A stored settings document
-- spells out every setting, so a camera added while the default was off says
-- `false` whether or not anyone chose it: every camera is turned on. One
-- turned off afterwards stays off. NULL reads as the defaults already.
UPDATE cameras SET settings_json = json_set(settings_json, '$.llhls', json('true'))
WHERE settings_json IS NOT NULL;
