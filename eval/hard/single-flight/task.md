`Cache::get_or_load` runs the loader several times when threads ask for the same missing key
at once, so a cold start sends the same catalog request many times. Change it so that:

- Threads that ask for a key while it is being loaded wait and share that one result.
- Loading one key never blocks access to another key.
- An error is returned to the caller whose loader failed and is not cached. A waiting thread
  then runs its own loader.
- A panicking loader counts as failed: waiting threads must not hang or panic.

Keep the public API and use only the standard library.
