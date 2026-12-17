import Lake
open Lake DSL

require mathlib from git "https://github.com/leanprover-community/mathlib4" @ "v4.36.0"

package canq

@[default_target]
lean_lib Canq
