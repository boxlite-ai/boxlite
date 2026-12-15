// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

// API startup and the CLI must use PostgreSQL's two-integer lock space ('BOXL', 'MIGR').
export const MIGRATION_LOCK_KEY = [0x424f584c, 0x4d494752] as const
