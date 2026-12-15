#!/usr/bin/env bash
# Copyright 2026 the birdsong Authors
# SPDX-License-Identifier: Apache-2.0 OR MIT

set -eu
while IFS= read -r -d '' file; do
    if ! head -n 1 "$file" | grep -Eq '^// Copyright (19|20)[0-9]{2} the birdsong Authors$' ||
       ! sed -n '2p' "$file" | grep -Fxq '// SPDX-License-Identifier: Apache-2.0 OR MIT'; then
        echo "Missing Rust copyright or license header in $file" >&2
        exit 1
    fi
done < <(find crates -type f -name '*.rs' -print0)
