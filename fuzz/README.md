# Fuzz targets

Own workspace, nightly only, not part of the build or of a release.

| Target | Reads |
|---|---|
| `activity` | a call of Microsoft Teams, and a reply with member details |
| `html` | HTML turned into plain text |

```
cp Cargo.lock fuzz/    # fuzz the shipped versions
cargo +nightly fuzz run --release <target> -- -rss_limit_mb=2048 -max_total_time=1800
```

`corpus/` and `artifacts/` stay untracked. A crash input never enters the repo: write the test for the rule it breaks.
