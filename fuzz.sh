#!/bin/bash
# Fuzzing helper script for asset-io

set -e

echo "=== asset-io Fuzzing Helper ==="
echo ""

# Check for nightly toolchain
if ! rustup toolchain list | grep -q nightly; then
    echo "⚠️  Nightly toolchain not found. Installing..."
    rustup toolchain install nightly
fi

# Function to run a fuzz target
run_fuzz() {
    local target=$1
    local duration=${2:-60}  # Default 60 seconds
    shift 2
    
    # The corpus is not tracked; start it from the committed seeds, keeping what
    # earlier runs found.
    if [ -d "fuzz/seeds/$target" ]; then
        mkdir -p "fuzz/corpus/$target" || return
        # cp -n exits non-zero when a seed is already in the corpus.
        cp -n "fuzz/seeds/$target"/* "fuzz/corpus/$target"/ || true
    fi
    case "$target" in
        fuzz_parse|fuzz_write|fuzz_conform)
            mkdir -p "fuzz/corpus/$target" || return
            for fixture in tests/fixtures/*.{jpeg,jpg,png,HEIC,heic,heif,avif,m4a,gif,mp3,svg,wav,webp,pdf,tif,zip}; do
                if [ -f "$fixture" ]; then
                    cp -n "$fixture" "fuzz/corpus/$target/" || true
                fi
            done
            ;;
    esac

    echo "Running $target for ${duration} seconds..."
    cargo +nightly fuzz run "$target" -- \
        "-max_total_time=$duration" -timeout=15 -rss_limit_mb=2048 "$@"
}

# Display available commands
case "${1:-help}" in
    list)
        echo "Available fuzz targets:"
        echo "  - fuzz_parse   : General file parsing (all formats)"
        echo "  - fuzz_write   : Write operations with updates"
        echo "  - fuzz_xmp     : XMP metadata parsing and modification"
        echo "  - fuzz_mpf     : Multi-Picture Format index parsing and rewriting"
        echo "  - fuzz_conform : What parses must keep the promises of every handler"
        ;;

    parse)
        run_fuzz fuzz_parse "${2:-60}" "${@:3}"
        ;;

    write)
        run_fuzz fuzz_write "${2:-60}" "${@:3}"
        ;;

    mpf)
        run_fuzz fuzz_mpf "${2:-60}" "${@:3}"
        ;;

    xmp)
        run_fuzz fuzz_xmp "${2:-60}" "${@:3}"
        ;;

    conform)
        run_fuzz fuzz_conform "${2:-60}" "${@:3}"
        ;;
    
    all)
        echo "Running all fuzz targets for ${2:-60} seconds each..."
        failed=0
        for target in fuzz_parse fuzz_write fuzz_xmp fuzz_mpf fuzz_conform; do
            if run_fuzz "$target" "${2:-60}" "${@:3}"; then
                echo "$target completed"
            else
                echo "$target failed" >&2
                failed=1
            fi
        done
        exit "$failed"
        ;;
    
    build)
        echo "Building all fuzz targets..."
        cargo +nightly fuzz build
        echo "✅ All fuzz targets built successfully"
        ;;
    
    clean)
        echo "Cleaning fuzz artifacts..."
        rm -rf fuzz/artifacts/
        echo "✅ Cleaned"
        ;;
    
    *)
        echo "Usage: $0 <command> [duration_seconds] [libfuzzer_options...]"
        echo ""
        echo "Commands:"
        echo "  list      - List available fuzz targets"
        echo "  parse     - Fuzz file parsing (default: 60s)"
        echo "  write     - Fuzz write operations (default: 60s)"
        echo "  xmp       - Fuzz XMP handling (default: 60s)"
        echo "  mpf       - Fuzz the Multi-Picture Format index (default: 60s)"
        echo "  conform   - Fuzz handler conformance (default: 60s)"
        echo "  all       - Run all fuzz targets (default: 60s each)"
        echo "  build     - Build all fuzz targets"
        echo "  clean     - Remove fuzz artifacts"
        echo ""
        echo "Examples:"
        echo "  $0 parse 300       # Fuzz parsing for 5 minutes"
        echo "  $0 all 120         # Run all fuzzers for 2 minutes each"
        echo "  $0 build           # Just build without running"
        ;;
esac
