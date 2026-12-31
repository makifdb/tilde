tilde crashed while listing sessions: `byte index 24 is not a char boundary`. The
session title was "Oturum başlığı düzeltildiği". Fix this panic wherever it can happen
in this crate. The documented limits must not change.
