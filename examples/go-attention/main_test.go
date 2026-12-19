// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

package main

import (
	"strings"
	"testing"
)

const baseline = `{"version":1,"ok":true,"data":{"kind":"baseline","sequence":1,"events":[
    {"kind":"attention","workspace":{"id":"w"},"session":{"host":"pi","id":"s"},"phase":"failed"},
    {"kind":"attention","workspace":{"id":"w"},"session":{"host":"pi","id":"s","agent":"a"},"phase":"permission_requested"}
]}}`
const delta = `{"version":1,"ok":true,"data":{"kind":"delta","sequence":7,"events":[
    {"kind":"attention","workspace":{"id":"w"},"session":{"host":"pi","id":"s"},"phase":null}
]}}`

func TestAtomicCountsAndReplacement(t *testing.T) {
	var out strings.Builder
	if err := follow(strings.NewReader(baseline+delta+baseline), &out); err != nil {
		t.Fatal(err)
	}
	if out.String() != "awaiting approval 1   failed 1\nawaiting approval 1   failed 0\nawaiting approval 1   failed 1\n" {
		t.Fatal(out.String())
	}
}

func TestRejectUnanchoredAndStaleDeltas(t *testing.T) {
	for _, data := range []string{delta, baseline + delta + delta} {
		if follow(strings.NewReader(data), &strings.Builder{}) == nil {
			t.Fatal("accepted invalid sequence")
		}
	}
}
