// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

// Feed this program the output of birdsong subscribe --events attention --json.
package main

import (
	"encoding/json"
	"fmt"
	"io"
	"os"
)

type actor struct{ workspace, host, session, agent string }

type notice struct {
	Kind      string
	Workspace struct{ ID string }
	Session   struct{ Host, ID, Agent string }
	Phase     *string
}

type envelope struct {
	Version int
	OK      bool
	Data    struct {
		Kind     string
		Sequence uint64
		Events   []notice
	}
}

// State belongs to one connection. Publish counts only after a complete batch.
func follow(in io.Reader, out io.Writer) error {
	decoder := json.NewDecoder(in)
	var active map[actor]string
	var last uint64
	for {
		var frame envelope
		if err := decoder.Decode(&frame); err != nil {
			if err == io.EOF && active != nil {
				return nil
			}
			return err
		}
		batch := frame.Data
		if !frame.OK || frame.Version != 1 || batch.Events == nil {
			return fmt.Errorf("expected a Birdsong v1 batch")
		}
		switch batch.Kind {
		case "baseline":
			active = make(map[actor]string)
		case "delta":
			// Unrelated updates can advance the collector sequence.
			if active == nil || batch.Sequence <= last {
				return fmt.Errorf("expected a baseline followed by increasing sequences")
			}
		default:
			return fmt.Errorf("unknown batch kind")
		}
		last = batch.Sequence
		for _, e := range batch.Events {
			key := actor{e.Workspace.ID, e.Session.Host, e.Session.ID, e.Session.Agent}
			if e.Kind != "attention" || key.workspace == "" || key.host == "" || key.session == "" {
				return fmt.Errorf("expected an attention event")
			}
			if e.Phase == nil {
				delete(active, key)
			} else if *e.Phase == "permission_requested" || *e.Phase == "failed" {
				active[key] = *e.Phase
			} else {
				return fmt.Errorf("unknown attention phase")
			}
		}
		approvals := 0
		for _, phase := range active {
			if phase == "permission_requested" {
				approvals++
			}
		}
		if _, err := fmt.Fprintf(out, "awaiting approval %d   failed %d\n", approvals, len(active)-approvals); err != nil {
			return err
		}
	}
}

func main() {
	if err := follow(os.Stdin, os.Stdout); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	fmt.Fprintln(os.Stderr, "Stream ended. Counts are no longer current.")
}
