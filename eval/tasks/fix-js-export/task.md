app.js defines triple() but does not export it. Add the export so require()
can use it, then verify triple(4) == 12.
