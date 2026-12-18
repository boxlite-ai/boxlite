// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { readFileSync } from 'node:fs'
import { runDatabaseCommand, type Writers } from '../src/gcp-proxy-database.ts'

const { ring, ...writers }: Writers & { ring: string } = JSON.parse(readFileSync(0, 'utf8'))
await runDatabaseCommand(writers, '--activate-proxy-key', ring)
