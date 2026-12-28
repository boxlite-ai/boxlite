/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { billingAdmission } from '../box/services/billing-admission'
import { BillingAdmissionGuard } from '../box/guards/billing-admission.guard'
import { BoxVolumeAttachmentGuard } from '../box/guards/box-volume-attachment.guard'
import {
  Controller,
  ExecutionContext,
  Get,
  Post,
  Put,
  Delete,
  Head,
  Body,
  Param,
  Query,
  HttpCode,
  UseGuards,
  UsePipes,
  Logger,
  Req,
  BadRequestException,
  InternalServerErrorException,
  Optional,
  HttpException,
} from '@nestjs/common'
import { BoxConflictError } from '../box/errors/box-conflict.error'
import { BoxReadinessError } from '../box/errors/box-readiness.error'
import { SkipThrottle } from '@nestjs/throttler'
import { ApiTags, ApiBearerAuth, ApiResponse, ApiExcludeController } from '@nestjs/swagger'
import { Request } from 'express'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import {
  OrganizationResourceActionGuard,
  ProxyBoxWrite,
} from '../organization/guards/organization-resource-action.guard'
import { RequiredOrganizationResourcePermissions } from '../organization/decorators/required-organization-resource-permissions.decorator'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { AuthContext } from '../common/decorators/auth-context.decorator'
import { ThrottlerScope } from '../common/decorators/throttler-scope.decorator'
import { UserContext } from '../common/decorators/user-context.decorator'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import { OrganizationAuthContext } from '../common/interfaces/auth-context.interface'
import { extendedRequest } from '../box/utils/extended-outbound'
import { BoxService, type SpeculativeAdmissionWork } from '../box/services/box.service'
import { BoxRuntimeOperationsService } from '../box/services/box-runtime-operations.service'
import { BoxStateWaiterService } from '../box/services/box-state-waiter.service'
import { CheckpointRecoverService } from '../box/services/checkpoint-recover.service'
import { recordBoxRequested } from '../box/utils/box-business-event.util'
import { Box } from '../box/entities/box.entity'
import { BoxState } from '../box/enums/box-state.enum'
import { BoxCreationAdmission } from '../box/enums/box-creation-admission.enum'
import { BoxDesiredState } from '../box/enums/box-desired-state.enum'
import { BoxResponseDto, ListBoxesResponseDto } from './dto/box-response.dto'
import { BoxResourcesResponseDto, ResizeBoxDto } from './dto/resize-box.dto'
import { ListMountsResponseDto, MountInfoDto, MountRequestDto, MountTargetQueryDto } from './dto/mount.dto'
import { CreateBoxDto, InboundNetworkSpecDto, OutboundNetworkSpecDto } from './dto/create-box.dto'
import { validateOutboundPut } from './outbound-put'
import { boxToBoxResponse, createBoxToCreateBox } from './mappers/box-to-box.mapper'
import { Audit, AUDIT_TARGET_ID, MASKED_AUDIT_VALUE, TypedRequest } from '../audit/decorators/audit.decorator'
import { AuditAction } from '../audit/enums/audit-action.enum'
import { AuditTarget } from '../audit/enums/audit-target.enum'
import { CommerceBoxLimitService } from './commerce-box-limit.service'
import { BoxUsageDto } from '../usage/dto/box-usage.dto'
import { BoxUsageService } from '../usage/services/box-usage.service'
import { ReplayValidationPipe } from '../common/replay-validation.pipe'
import { noEffect } from '../common/replay-no-effect'
import { Context } from '../common/context/context'
import { BoxPageQuery } from './dto/box-page-query.dto'
import { ObserveBoxReadiness, ON_BOX_STARTED } from '../box/interceptors/box-readiness.interceptor'
import { runTimedOperation, WithInstrumentation } from '../common/decorators/otel.decorator'
import { SpeculativeCreateAdmissionService } from './speculative-create-admission.service'

const CHECKPOINT_BOX_NAME = /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/

// Ceiling for the error-path diagnostic read in
// persistedStartupFailureOrArtifact: it shares the wait lane the request
// already found hanging, so it must never outlive the failure it explains.
// The deadline leaves the original error standing, which was the answer
// before the read existed. (Same pattern as the state waiter's
// TIMED_OUT_DIAGNOSTIC_READ_DEADLINE_MS.)
const PERSISTED_FAILURE_READ_DEADLINE_MS = 2_000

function admittedBox({ id, state, errorReason, failureCode, recoverable }: Box) {
  return { id, state, errorReason, failureCode, recoverable, admitted: true as const }
}

// Spec-first surface: the contract is openapi/box.openapi.yaml, not the
// generated product spec (which `:prefix` routes would render invalid).
@ApiExcludeController()
@ApiTags('BoxLite REST')
@Controller(['v1/boxes', 'v1/:prefix/boxes'])
@UseGuards(CombinedAuthGuard, OrganizationResourceActionGuard)
// The spec declares `additionalProperties: false` on CreateBoxRequest, and the
// other two servers enforce it — `boxlite serve` through
// `#[serde(deny_unknown_fields)]`, the reference server through
// `extra="forbid"`. Without this, a body carrying a sandbox knob
// (`security`, `advanced.security`, `privileged`) or a host path
// (`rootfs_path`) is accepted and silently forgotten: the caller gets a 201
// and a box that ignored what they asked for.
//
// Scoped to this controller rather than the global pipe in main.ts, which also
// serves the dashboard, admin, runner-callback and webhook routes — none of
// which are covered by this spec, and all of which would change behaviour in
// the same commit.
//
// `whitelist` alone only strips unknown fields; `forbidNonWhitelisted` is what
// turns a stripped field into a 400. Both are required.
@UsePipes(new ReplayValidationPipe({ transform: true, whitelist: true, forbidNonWhitelisted: true }))
@ApiBearerAuth()
export class BoxliteBoxController {
  private readonly logger = new Logger(BoxliteBoxController.name)

  constructor(
    private readonly boxService: BoxService,
    private readonly boxStateWaiter: BoxStateWaiterService,
    private readonly commerceBoxLimitService: CommerceBoxLimitService,
    private readonly checkpointRecoverService: CheckpointRecoverService,
    private readonly boxUsageService: BoxUsageService,
    @Optional() private readonly speculativeAdmission?: SpeculativeCreateAdmissionService,
    @Optional() private readonly runtimeOperations?: BoxRuntimeOperationsService,
  ) {}

  @Post()
  @ProxyBoxWrite('create')
  @UseGuards(BoxVolumeAttachmentGuard, BillingAdmissionGuard)
  @ObserveBoxReadiness('create')
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  @HttpCode(201)
  @ApiResponse({
    status: 201,
    description: 'Box created',
    type: BoxResponseDto,
  })
  @Audit({
    action: AuditAction.CREATE,
    targetType: AuditTarget.BOX,
    targetIdFromResult: (result: BoxResponseDto) => result?.box_id,
    requestMetadata: {
      body: (req: TypedRequest<CreateBoxDto>) => ({
        name: req.body?.name,
        image: req.body?.image,
        checkpoint_id: req.body?.checkpoint_id,
        user: req.body?.user,
        env: req.body?.env
          ? Object.fromEntries(Object.keys(req.body?.env).map((key) => [key, MASKED_AUDIT_VALUE]))
          : undefined,
        secrets: req.body?.secrets?.map((entry) => {
          if (!entry || typeof entry !== 'object') return {}
          if ('secret' in entry) return { secret: typeof entry.secret === 'string' ? entry.secret : undefined }
          return { name: entry.name, hosts: entry.hosts, value: MASKED_AUDIT_VALUE }
        }),
        cpus: req.body?.cpus,
        memory_mib: req.body?.memory_mib,
        disk_size_gb: req.body?.disk_size_gb,
        working_dir: req.body?.working_dir,
        detach: req.body?.detach,
        auto_stop: req.body?.auto_stop,
        auto_delete: req.body?.auto_delete,
        auto_resume: req.body?.auto_resume,
        network: req.body?.network,
      }),
    },
  })
  @WithInstrumentation('box.create_http')
  async createBox(
    @AuthContext() authContext: OrganizationAuthContext,
    @Body() dto: CreateBoxDto,
    @UserContext() ctx: Context,
    @Req() request?: Request,
  ): Promise<BoxResponseDto> {
    const outbound = dto.network?.outbound
    if (outbound?.udp !== undefined && (!outbound.proxy || (outbound.udp === 'proxy' && outbound.mode !== 'enabled')))
      throw new BadRequestException('UDP forwarding requires an enabled proxy binding')
    if (dto.checkpoint_id !== undefined) {
      if (outbound?.proxy !== undefined) throw new BadRequestException('Restore cannot override a saved proxy')
      return this.createBoxFromCheckpoint(authContext, dto, ctx, request)
    }

    const organization = authContext.organization
    const createBoxDto = createBoxToCreateBox(dto)
    let speculativeWork: SpeculativeAdmissionWork | undefined
    let boxId: string | undefined
    // The in-flight token releases with the deferred admission inside the try;
    // this flag routes the finally backstop to the early-failure paths only.
    let deferredAdmission = false
    try {
      const proxy = dto.network?.outbound?.proxy
      if (proxy === undefined && !extendedRequest(createBoxDto) && this.speculativeAdmission?.isEnabled()) {
        speculativeWork = await this.speculativeAdmission.start(organization)
      }
      const maxCreatedBoxes =
        speculativeWork?.maxCreatedBoxes ?? this.commerceBoxLimitService.resolveMaxCreatedBoxes(organization.id)
      void maxCreatedBoxes.catch(() => undefined)

      let box = await this.boxService.create(createBoxDto, organization, ctx, {
        ...(proxy !== undefined ? { proxy, udp: outbound?.udp, proxyCaller: proxyCaller(authContext) } : {}),
        ...(speculativeWork ? { speculativeAdmission: speculativeWork } : { maxCreatedBoxesPromise: maxCreatedBoxes }),
        createdBy: authContext.userId,
        onStarted: request?.[ON_BOX_STARTED],
      })
      boxId = box.id
      if (request) request[AUDIT_TARGET_ID] = box.id

      if (speculativeWork && speculativeWork.persistedAdmission === BoxCreationAdmission.PENDING) {
        deferredAdmission = true
        const abort = new AbortController()
        const admission = this.speculativeAdmission!.finalize(box, speculativeWork, abort.signal)
          .catch((error) => {
            // A startup failure aborts finalize mid-flight, so the rejection can
            // surface as the waiter's AbortError instead of the cause; keep the
            // persisted admission reason meaningful either way.
            const reason =
              (error as Error | undefined)?.name === 'AbortError' ? 'startup failed before admission completed' : error
            // The reject() compensation runs in the background: a slow or hung
            // Commerce/PG round-trip inside it must not delay the error this
            // request is about to report. The persistent pending/rejected
            // worker owns a failed reject, and done() is idempotent, so the
            // background chain only tidies the in-flight token afterwards.
            void this.speculativeAdmission!.reject(box, reason)
              .catch(() => undefined)
              .finally(() => void speculativeWork.done())
            abort.abort()
            throw error
          })
          .finally(() => {
            // The in-flight token releases when the deferred admission settles —
            // not when the HTTP response returns, which can precede finalize on
            // a startup wait timeout. The token is idempotent and the stale
            // sweep bounds a hung Commerce read.
            void speculativeWork.done()
          })
        const started =
          box.state === BoxState.STARTED
            ? Promise.resolve(box)
            : this.boxStateWaiter.waitForStarted(
                box.id,
                organization.id,
                30,
                request?.[ON_BOX_STARTED],
                {
                  id: box.id,
                  state: box.state,
                  errorReason: box.errorReason,
                  // Same INSERT this request made — the freshFromInsert skip
                  // applies here too (identical contract to the branch below).
                  freshFromInsert: true,
                  speculative: true,
                  admitted: true as const,
                },
                abort.signal,
                'create',
              )
        const observedStartup = started.catch((error) => {
          // Only a settled startup failure aborts the deferred admission: a
          // wait timeout keeps the box starting, and transient read errors
          // leave admission free to commit behind the failed request.
          if (error instanceof BoxReadinessError) abort.abort()
          throw error
        })
        const admissionOutcome = admission.then(
          (admitted) => ({ kind: 'admission-committed' as const, box: admitted }),
          (error) => ({ kind: 'admission-failed' as const, error }),
        )
        const startupOutcome = observedStartup.then(
          (started) => ({ kind: 'startup-committed' as const, box: started }),
          (error) => ({ kind: 'startup-failed' as const, error }),
        )
        // The response returns at the first settlement — a startup failure or
        // timeout must not wait for Commerce.
        const first = await Promise.race([admissionOutcome, startupOutcome])
        switch (first.kind) {
          case 'admission-committed': {
            const startup = await startupOutcome
            if (startup.kind === 'startup-failed') throw startup.error
            box = startup.box
            break
          }
          case 'admission-failed': {
            // The admitted guard's 409 and an abort are artifacts of the
            // admission race itself, not answers about what failed: when a
            // runner failure already settled the row to ERROR, one error-path
            // read reports the persisted failure instead. Commercial
            // rejections are not artifacts and report untouched.
            const isArtifact =
              first.error instanceof BoxConflictError || (first.error as Error | undefined)?.name === 'AbortError'
            throw isArtifact
              ? await this.persistedStartupFailureOrArtifact(box.id, organization.id, first.error)
              : first.error
          }
          case 'startup-failed': {
            // An AbortError startup rejection is the artifact of this handler
            // aborting finalize (or of a cancel from the admission side): a
            // commercial rejection that raced it wins the report. A settled
            // startup failure (BoxReadinessError) is the real cause and wins
            // over finalize's abort artifact — including the admitted guard's
            // BoxConflictError, which is the admission race's own artifact of
            // that same runner failure and not a commercial rejection.
            const isAbortArtifact = (first.error as Error | undefined)?.name === 'AbortError'
            const readinessFailure = first.error instanceof BoxReadinessError
            if (isAbortArtifact || readinessFailure) {
              const settled = await admissionOutcome
              if (settled.kind === 'admission-failed') {
                const settledError = settled.error as Error | undefined
                // Both the abort and the admitted guard's 409 are artifacts of
                // the admission race itself, whichever outcome landed first.
                const settledArtifact = settledError?.name === 'AbortError' || settled.error instanceof BoxConflictError
                if (!settledArtifact) {
                  throw settled.error
                }
                // A readiness failure already carries the row's persisted
                // verdict, so it reports directly; an abort artifact reads the
                // row once below for the runner's persisted failure, keeping
                // the admitted guard's 409 — not the abort — as the fallback.
                if (readinessFailure) {
                  throw first.error
                }
                throw await this.persistedStartupFailureOrArtifact(
                  box.id,
                  organization.id,
                  settled.error instanceof BoxConflictError ? settled.error : first.error,
                )
              }
            }
            throw first.error
          }
          case 'startup-committed': {
            const admission = await admissionOutcome
            if (admission.kind === 'admission-failed') {
              // The admitted guard's 409 is the admission race's own artifact,
              // not an answer about the Box that did start: one error-path read
              // reports the persisted failure when the row carries one, and
              // keeps the 409 otherwise. Commercial rejections are not
              // artifacts and report untouched.
              if (admission.error instanceof BoxConflictError) {
                throw await this.persistedStartupFailureOrArtifact(box.id, organization.id, admission.error)
              }
              throw admission.error
            }
            box = first.box
            break
          }
        }
      } else if (box.state !== BoxState.STARTED) {
        box = await this.boxStateWaiter.waitForStarted(
          box.id,
          organization.id,
          30,
          request?.[ON_BOX_STARTED],
          { id: box.id, state: box.state, errorReason: box.errorReason, freshFromInsert: true, admitted: true },
          undefined,
          'create',
        )
      }
      return boxToBoxResponse(box)
    } catch (error) {
      if (!organization)
        throw new BadRequestException({
          message: 'An organization is required to create a box',
          code: 'invalid_argument',
        })
      this.logCreateFailure(error, dto, organization.id, boxId)
      throw error
    } finally {
      // The token releases with the deferred admission above; this backstop
      // covers failures that happen before that work was ever created.
      if (!deferredAdmission) await speculativeWork?.done()
    }
  }

  /**
   * One error-path read — the only extra SELECT the failure paths above pay:
   * an admission artifact (the admitted guard's 409, an abort) says nothing
   * about what failed, but the row often already carries the runner's
   * persisted verdict. When it does, the persisted reason becomes the reported
   * readiness failure; any other state, or a failed read, keeps the original
   * error. A settled readiness failure never reaches this read — it already
   * carries the persisted reason. Commercial rejections never reach this
   * read: they are not artifacts and report untouched.
   */
  private async persistedStartupFailureOrArtifact(
    boxId: string,
    organizationId: string,
    fallback: unknown,
  ): Promise<unknown> {
    let deadline: NodeJS.Timeout | undefined
    try {
      // Cache-off: the verdict may have been written moments ago by the job
      // completion path, and a stale lookup entry must not hide it. The read
      // races a short deadline: it shares the wait lane this request already
      // found hanging, and a read that never settles must not hold the
      // response past the failure it explains — the deadline returns the
      // fallback instead. Both losing branches resolve their own rejection,
      // so a failure landing after the deadline won cannot surface unhandled.
      const read = await Promise.race([
        this.boxService.findCreatingBox(boxId, organizationId).then(
          (box) => ({ box, error: undefined as unknown }),
          (error) => ({ box: undefined, error }),
        ),
        new Promise<{ box: undefined; error: unknown }>((resolve) => {
          deadline = setTimeout(
            () => resolve({ box: undefined, error: new Error('persisted startup failure read exceeded its deadline') }),
            PERSISTED_FAILURE_READ_DEADLINE_MS,
          )
        }),
      ])
      if (read.box) {
        if (read.box.state === BoxState.ERROR) {
          return new BoxReadinessError(read.box, boxId)
        }
      } else {
        // A failed or timed-out read leaves the original error standing,
        // which was the answer before this recovery existed.
        this.logger.warn(`Persisted startup failure read for box ${boxId} did not answer: ${read.error}`)
      }
    } finally {
      clearTimeout(deadline)
    }
    return fallback
  }

  private logCreateFailure(error: unknown, dto: CreateBoxDto, organizationId: string, boxId?: string): void {
    const statusCode = error instanceof HttpException ? error.getStatus() : 500
    const response = error instanceof HttpException ? error.getResponse() : undefined
    const responseCode =
      response && typeof response === 'object' && !Array.isArray(response)
        ? (response as Record<string, unknown>).code
        : undefined
    const databaseErrorCode = (error as { driverError?: { code?: unknown } })?.driverError?.code
    this.logger.error(
      {
        event: 'box.create.failed',
        organizationId,
        ...(boxId ? { boxId } : {}),
        statusCode,
        ...(typeof responseCode === 'string' ? { code: responseCode } : {}),
        errorName: error instanceof Error ? error.name : 'Error',
        ...(typeof databaseErrorCode === 'string' ? { databaseErrorCode } : {}),
        volumeCount: dto.volumes?.length ?? 0,
        volumeIds: dto.volumes?.map((volume) => volume.managed_volume) ?? [],
        mountPaths: dto.volumes?.map((volume) => volume.guest_path) ?? [],
      },
      'Box creation failed',
    )
  }

  /** Admit an inherited configuration, record its request, then wait without losing its identity. */
  private async createBoxFromCheckpoint(
    authContext: OrganizationAuthContext,
    dto: CreateBoxDto,
    ctx: Context,
    request?: Request,
  ): Promise<BoxResponseDto> {
    const overrides = Object.entries(dto)
      .filter(([field, value]) => value !== undefined && field !== 'checkpoint_id' && field !== 'name')
      .map(([field]) => field)
    if (overrides.includes('image')) {
      throw noEffect(new BadRequestException('checkpoint_id and image are mutually exclusive'))
    }
    if (overrides.length) {
      throw noEffect(
        new BadRequestException(
          `A box created from a checkpoint inherits its settings; only name may be set, remove: ${overrides.join(', ')}`,
        ),
      )
    }
    if (dto.name !== undefined && (typeof dto.name !== 'string' || !CHECKPOINT_BOX_NAME.test(dto.name))) {
      throw noEffect(new BadRequestException('Invalid box name'))
    }

    const box = await this.checkpointRecoverService.createBox(
      authContext.organization,
      dto.checkpoint_id,
      dto.name,
      () => this.commerceBoxLimitService.resolveMaxCreatedBoxes(authContext.organizationId),
    )
    recordBoxRequested('box.create', box, ctx)
    if (request) request[AUDIT_TARGET_ID] = box.id
    try {
      return boxToBoxResponse(
        await this.boxStateWaiter.waitForStarted(
          box.id,
          authContext.organizationId,
          30,
          request?.[ON_BOX_STARTED],
          // Import can publish a failure before registration, so keep the post-subscribe read.
          box.state === BoxState.STARTED ? undefined : admittedBox(box),
          undefined,
          'create',
        ),
      )
    } catch (error) {
      // Admission already created this identity. Clients must query it after
      // any wait failure instead of submitting another anonymous Box.
      const status = error instanceof HttpException ? error.getStatus() : 500
      const detail = error instanceof HttpException ? error.getResponse() : 'Checkpoint box creation failed'
      throw new HttpException(
        { ...(typeof detail === 'string' ? { message: detail } : detail), boxId: box.id },
        status,
        {
          cause: error,
        },
      )
    }
  }

  /** Page the authenticated organization's live inventory with a continuation only when matches remain. */
  @Get()
  @ApiResponse({
    status: 200,
    description: 'List boxes',
    type: ListBoxesResponseDto,
  })
  async listBoxes(
    @AuthContext() authContext: OrganizationAuthContext,
    @Query() page: BoxPageQuery,
    @Param('prefix') prefix?: string,
  ): Promise<ListBoxesResponseDto> {
    const organizationId = authContext.organizationId
    if (
      !organizationId ||
      authContext.organization?.id !== organizationId ||
      (prefix && prefix !== 'default' && prefix !== organizationId)
    ) {
      throw new BadRequestException('A resolved organization is required to list boxes')
    }
    const boxes = await this.boxService.findInventory(organizationId, {
      pageSize: page.pageSize,
      status: page.status,
      after: page.after(organizationId),
    })
    const returned = boxes.slice(0, page.pageSize)
    const dtos = await this.boxService.toBoxDtos(returned)
    return {
      boxes: dtos.map(boxToBoxResponse),
      ...(boxes.length > page.pageSize
        ? { next_page_token: page.next(organizationId, returned[returned.length - 1].id) }
        : {}),
    }
  }

  // Express also matches HEAD against GET, so register the explicit HEAD route first.
  @Head(':boxId')
  @HttpCode(204)
  async headBox(@AuthContext() authContext: OrganizationAuthContext, @Param('boxId') boxId: string): Promise<void> {
    await this.boxService.findOneByIdOrName(boxId, authContext.organizationId)
  }

  @Get(':boxId')
  @ApiResponse({
    status: 200,
    description: 'Box details',
    type: BoxResponseDto,
  })
  async getBox(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
  ): Promise<BoxResponseDto> {
    const box = await this.boxService.findOneByIdOrName(boxId, authContext.organizationId)
    const dto = await this.boxService.toBoxDtoWithExitCode(box)
    return boxToBoxResponse(dto)
  }

  // Polling usage must not use up the quota the organization's other requests share.
  @Get(':boxId/usage')
  @UseGuards(AuthenticatedRateLimitGuard)
  @ThrottlerScope('box-usage')
  @SkipThrottle({ authenticated: true })
  async getBoxUsage(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
  ): Promise<BoxUsageDto> {
    return this.boxUsageService.getUsage(boxId, authContext.organizationId)
  }

  @Delete(':boxId')
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.DELETE_BOXES])
  @HttpCode(204)
  @Audit({
    action: AuditAction.DELETE,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
  })
  async removeBox(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @UserContext() ctx: Context,
    @Req() request?: Request,
  ) {
    const box = await this.boxService.findOneByIdOrName(boxId, authContext.organizationId)
    if (request) request[AUDIT_TARGET_ID] = box.id
    // ID only: a name fallback could select another Box whose name equals this ID.
    await runTimedOperation('box.delete', { component: 'BoxService', method: 'destroy' }, () =>
      this.boxService.destroy(box.id, authContext.organizationId, ctx, 'id'),
    )
  }

  @Post(':boxId/start')
  @ProxyBoxWrite('start')
  @UseGuards(BillingAdmissionGuard)
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  @ApiResponse({
    status: 201,
    description: 'Box start requested',
    type: BoxResponseDto,
  })
  @Audit({
    action: AuditAction.START,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
    targetIdFromResult: (result: BoxResponseDto) => result?.box_id,
  })
  @ObserveBoxReadiness('start')
  async startBox(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @UserContext() ctx: Context,
    @Req() request?: Request,
  ): Promise<BoxResponseDto> {
    let box = await this.boxService.findOneByIdOrName(boxId, authContext.organizationId)
    if (request) request[AUDIT_TARGET_ID] = box.id

    // Before the in-progress fast path too: a speculative Box still pending
    // admission (or an uncompensated rejection) sits in exactly the states the
    // fast path waits on, and waiting must not serve it before start()'s own
    // assert would. Pure check on the loaded entity, no IO.
    this.boxService.assertCommerciallyAdmitted(box)
    billingAdmission.assertAllowed(box.organizationId)
    if (this.isStartAlreadyInProgress(box)) {
      const dto = await this.boxStateWaiter.waitForStarted(
        box.id,
        authContext.organizationId,
        30,
        request?.[ON_BOX_STARTED],
        { id: box.id, admitted: true as const },
        undefined,
        'start',
      )
      return boxToBoxResponse(dto)
    }

    box = await runTimedOperation('box.start_submit', { component: 'BoxService', method: 'start' }, () =>
      this.boxService.start(box.id, authContext.organization, ctx, { idOnly: true }),
    )
    if (box.state === BoxState.STARTED) request?.[ON_BOX_STARTED]?.()
    let dto = await this.boxService.toBoxDto(box)
    if (dto.state !== BoxState.STARTED) {
      dto = await this.boxStateWaiter.waitForStarted(
        box.id,
        authContext.organizationId,
        30,
        request?.[ON_BOX_STARTED],
        { id: box.id, admitted: true as const },
        undefined,
        'start',
      )
    }
    return boxToBoxResponse(dto)
  }

  @Post(':boxId/stop')
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  @ApiResponse({
    status: 201,
    description: 'Box stop requested',
    type: BoxResponseDto,
  })
  @Audit({
    action: AuditAction.STOP,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
    targetIdFromResult: (result: BoxResponseDto) => result?.box_id,
  })
  async stopBox(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @UserContext() ctx: Context,
    @Req() request?: Request,
  ): Promise<BoxResponseDto> {
    const found = await this.boxService.findOneByIdOrName(boxId, authContext.organizationId)
    if (request) request[AUDIT_TARGET_ID] = found.id
    const box = await runTimedOperation('box.stop', { component: 'BoxService', method: 'stop' }, () =>
      this.boxService.stop(found.id, authContext.organizationId, ctx, undefined, 'id'),
    )
    const dto = await this.boxService.toBoxDto(box)
    return boxToBoxResponse(dto)
  }

  // The dashboard, CLI and SDKs all change inbound mode here, and only here.
  @Put(':boxId/network/inbound')
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  @ApiResponse({
    status: 200,
    description: 'Inbound access after the change',
    type: InboundNetworkSpecDto,
  })
  @Audit({
    action: AuditAction.UPDATE_INBOUND_ACCESS,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
    requestMetadata: {
      body: (req: TypedRequest<InboundNetworkSpecDto>) => ({ mode: req.body?.mode }),
    },
  })
  async updateInboundNetwork(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Body() dto: InboundNetworkSpecDto,
  ): Promise<InboundNetworkSpecDto> {
    const box = await this.boxService.updateInboundEnabled(boxId, dto.mode === 'enabled', authContext.organizationId)
    return { mode: box.inboundEnabled ? 'enabled' : 'disabled' }
  }

  @Put(':boxId/network/outbound')
  // Replay fingerprints omit headers. Check preconditions before interceptors run.
  @UseGuards({
    canActivate(context: ExecutionContext) {
      const { headers } = context.switchToHttp().getRequest<Request>()
      if ('if-match' in headers || 'x-boxlite-outbound-revision' in headers) {
        throw new BadRequestException('Conditional outbound updates are unsupported')
      }
      return true
    },
  })
  @ProxyBoxWrite('outbound')
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  @ApiResponse({ status: 200, type: OutboundNetworkSpecDto })
  @Audit({
    action: AuditAction.UPDATE_NETWORK_SETTINGS,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
    requestMetadata: {
      body: (req: TypedRequest<OutboundNetworkSpecDto>) => ({
        mode: req.body?.mode,
        allow_net: req.body?.allow_net,
        deny_net: req.body?.deny_net,
      }),
    },
  })
  async updateOutboundNetwork(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Body() dto: OutboundNetworkSpecDto | { proxy: string | null },
    @Req() req: Request,
  ): Promise<OutboundNetworkSpecDto & { proxy?: string | null }> {
    validateOutboundPut(dto, req.headers)
    const box = await this.boxService.setOutboundNetwork(
      boxId,
      'proxy' in dto
        ? { proxy: dto.proxy }
        : {
            mode: dto.mode,
            allow_net: dto.allow_net ?? [],
            ...(dto.deny_net !== undefined && { deny_net: dto.deny_net }),
            ...(dto.udp ? { udp: dto.udp } : {}),
          },
      authContext.organizationId,
      proxyCaller(authContext),
    )
    return {
      mode: box.outboundEnabled ? 'enabled' : 'disabled',
      allow_net: box.outboundAllowNet ?? [],
      ...(('deny_net' in dto && dto.deny_net !== undefined) || box.outboundDenyNet != null
        ? { deny_net: box.outboundDenyNet ?? [] }
        : {}),
      ...('proxy' in dto ? { proxy: dto.proxy } : dto.udp ? { udp: dto.udp } : {}),
    }
  }

  @Post(':boxId/resize')
  @UseGuards(BillingAdmissionGuard)
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  @HttpCode(200)
  @ApiResponse({
    status: 200,
    description: 'Updated or queried box resources',
    type: BoxResourcesResponseDto,
  })
  @Audit({
    action: AuditAction.RESIZE,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
    requestMetadata: {
      body: (req: TypedRequest<ResizeBoxDto>) => ({
        cpus: req.body?.cpus,
        memory_mib: req.body?.memory_mib,
        disk_size_gb: req.body?.disk_size_gb,
      }),
    },
  })
  async resizeBox(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Body() dto: ResizeBoxDto,
  ): Promise<BoxResourcesResponseDto> {
    return this.requireRuntimeOperations().resizeBox(boxId, authContext.organization, dto)
  }

  @Get(':boxId/mounts')
  @ApiResponse({
    status: 200,
    description: 'Runtime mounts declared or active on the box',
    type: ListMountsResponseDto,
  })
  async listMounts(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
  ): Promise<ListMountsResponseDto> {
    const mounts = await this.requireRuntimeOperations().listMounts(boxId, authContext.organizationId)
    return { mounts }
  }

  @Post(':boxId/mounts')
  @UseGuards(BillingAdmissionGuard)
  @RequiredOrganizationResourcePermissions([
    OrganizationResourcePermission.WRITE_BOXES,
    OrganizationResourcePermission.READ_VOLUMES,
    OrganizationResourcePermission.WRITE_VOLUMES,
  ])
  @HttpCode(201)
  @ApiResponse({
    status: 201,
    description: 'Mount attached to the box',
    type: MountInfoDto,
  })
  @Audit({
    action: AuditAction.ATTACH,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
    requestMetadata: {
      body: (req: TypedRequest<MountRequestDto>) => ({
        managed_volume: req.body?.managed_volume,
        target: req.body?.target,
        sub_path: req.body?.sub_path,
        read_only: req.body?.read_only,
      }),
    },
  })
  async addMount(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Body() dto: MountRequestDto,
  ): Promise<MountInfoDto> {
    return this.requireRuntimeOperations().addMount(boxId, authContext.organization, dto)
  }

  @Get(':boxId/mounts/by-target')
  @ApiResponse({
    status: 200,
    description: 'Single mount looked up by target path',
    type: MountInfoDto,
  })
  async getMountByTarget(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Query() query: MountTargetQueryDto,
  ): Promise<MountInfoDto | null> {
    return this.requireRuntimeOperations().getMount(boxId, authContext.organizationId, query.target)
  }

  @Delete(':boxId/mounts/by-target')
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  @HttpCode(204)
  @Audit({
    action: AuditAction.DETACH,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
  })
  async removeMountByTarget(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Query() query: MountTargetQueryDto,
  ): Promise<void> {
    await this.requireRuntimeOperations().removeMount(boxId, authContext.organization, query.target)
  }

  private requireRuntimeOperations(): BoxRuntimeOperationsService {
    if (!this.runtimeOperations) {
      throw new InternalServerErrorException('BoxRuntimeOperationsService is not configured')
    }
    return this.runtimeOperations
  }

  private isStartAlreadyInProgress(box: Box): boolean {
    return (
      box.desiredState === BoxDesiredState.STARTED &&
      [BoxState.UNKNOWN, BoxState.CREATING, BoxState.STARTING, BoxState.RESTORING].includes(box.state)
    )
  }
}

function proxyCaller({ userId, apiKey }: OrganizationAuthContext) {
  return { userId, keyHash: apiKey ? apiKey.keyHash : null }
}
