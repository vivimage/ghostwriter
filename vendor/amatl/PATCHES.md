# amatl, vendored

A copy of [amatl](https://github.com/er-azh/amatl) at commit `faa2cb5` (CC0), used to render
pages for the whole-page capture (`src/whole_page.rs`). It is kept here for one change:

- `src/format/crdt.rs`: `toposort` orders a CRDT sequence with Kahn's algorithm a layer at a
  time instead of rescanning every remaining item per layer. Same order (a test checks it
  against the original on random sequences); linear instead of quadratic. A page whose erased
  strokes leave a chain of ~12,800 deleted items took about 4 s to parse on a Paper Pure,
  and takes under 0.1 s now.

To update: copy a newer amatl over this folder and reapply the change, or drop the folder
once the change is upstream.
