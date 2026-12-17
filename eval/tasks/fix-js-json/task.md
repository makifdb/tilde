`port(config)` parses JSON but reads an uppercase key, so it returns undefined.
Fix `app.js` so the lowercase `port` field is read, then verify with node.
