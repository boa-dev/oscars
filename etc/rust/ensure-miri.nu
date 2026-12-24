
let components = (rustup component list --toolchain nightly)
# Match any installed component whose name starts with `miri`, e.g.
# `miri-aarch64-apple-darwin (installed)`. The previous form was both
# x86-only and mis-parsed: nushell binds `or` tighter than the pipeline,
# so `$a | str contains "x" or $b | str contains "y"` tries to apply a cell
# path to a string and aborts the task.
let miri_installed = (
    $components
    | lines
    | any {|line| ($line | str starts-with "miri") and ($line | str contains "installed") }
)
if $miri_installed {
    print "Miri is already installed and ready!"
} else {
    print "Miri component not found on nightly. Installing..."
    rustup component add miri --toolchain nightly
    cargo +nightly miri setup
}
