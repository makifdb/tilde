config.json is invalid because of a trailing comma inside the nested server
object. Remove it, keep server.port at 3000, and validate with jq.
