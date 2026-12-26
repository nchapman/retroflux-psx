"""Temporary: package as a release does, and score the profile on every target."""
import runpy, sys
sys.path.insert(0, "recipe/tools")
import pgo

apply = pgo.rustflags

def scored(src, triple, env, work):
    flags = apply(src, triple, env, work)
    assert flags, "no play profile applied"
    text, named = pgo.stored(src, triple, env, work)
    print(f"::notice::{triple}: profile applied, {named:.1%} of its work named", flush=True)
    try:
        core = pgo.instrumented(src, triple, env, work)
        print(f"::notice::{triple}: {pgo.share(text, core.read_bytes()):.1%} matches the source", flush=True)
    except Exception as error:  # Scoring needs a second kind of build. Shipping doesn't.
        print(f"::warning::{triple}: could not score the match: {error}", flush=True)
    return flags

pgo.rustflags = scored
sys.argv = ["recipe/tools/release_build.py", *sys.argv[1:]]
runpy.run_path(sys.argv[0], run_name="__main__")
