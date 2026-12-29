// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

/** The part of `aws4` that BoxLite uses. The package ships no types. */
declare module 'aws4' {
  type Request = {
    host: string
    path: string
    method: string
    service: string
    region: string
    headers: Record<string, string>
  }
  export function sign(request: Request, credentials: { accessKeyId: string; secretAccessKey: string }): Request
}
