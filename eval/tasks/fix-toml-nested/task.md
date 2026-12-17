config.toml is invalid because the [server] table is declared twice. Merge it
into one table with port 3000 and host localhost, then validate with tomllib.
