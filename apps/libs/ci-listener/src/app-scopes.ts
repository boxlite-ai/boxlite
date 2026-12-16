/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { ExecutionJournal } from './execution/journal'
import { decodeScope, ExecutionScope, object, scopeKey } from './execution/model'
import { StateCorrupt } from './state/database'
import { ExecutionLease, ListenerState } from './state/store'

/** Original App provenance outlives connect bindings and mutable admission roles. */
export class ScopeApplications {
  constructor(
    private readonly state: ListenerState,
    private readonly rootKey: string,
    private readonly original: string,
  ) {}
  async initialize(lease: ExecutionLease): Promise<void> {
    lease = { ...lease }
    await new ExecutionJournal(this.state).check(lease)
    await this.checkRoot(lease)
  }
  private async checkRoot(lease: ExecutionLease): Promise<void> {
    const [root] = await this.state.read([this.rootKey], lease)
    if (
      !root ||
      root.schema !== 1 ||
      !object(root.payload) ||
      (root.payload.app !== this.original && root.payload.issuer !== this.original)
    )
      throw new StateCorrupt()
  }
  async application(lease: ExecutionLease, scope: ExecutionScope): Promise<string> {
    lease = { ...lease }
    scope = decodeScope(scope)
    await this.checkRoot(lease)
    // scope() validates the format and the App mapping together with the original scope.
    const { record } = await new ExecutionJournal(this.state).scope(lease, scopeKey(scope))
    if (!object(record.payload) || typeof record.payload.application !== 'string') throw new StateCorrupt()
    return record.payload.application
  }
  async define(lease: ExecutionLease, scope: ExecutionScope, application: string): Promise<string> {
    lease = { ...lease }
    scope = decodeScope(scope)
    await this.checkRoot(lease)
    return new ExecutionJournal(this.state).define(lease, scope, application)
  }
}
