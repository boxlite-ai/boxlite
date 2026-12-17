/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Logger, OnModuleInit, UnauthorizedException } from '@nestjs/common'
import { WebSocketGateway, WebSocketServer, OnGatewayInit } from '@nestjs/websockets'
import { Server, Socket } from 'socket.io'
import { createAdapter } from '@socket.io/redis-adapter'
import { BoxEvents } from '../../box/constants/box-events.constants'
import { BoxState } from '../../box/enums/box-state.enum'
import { BoxDto } from '../../box/dto/box.dto'
import { InjectRedis } from '@nestjs-modules/ioredis'
import Redis from 'ioredis'
import { JwtStrategy, jwtUserId } from '../../auth/jwt.strategy'
import { ApiKeyStrategy } from '../../auth/api-key.strategy'
import { OrganizationUserService } from '../../organization/services/organization-user.service'
import { isAuthContext } from '../../common/interfaces/auth-context.interface'
import { VolumeEvents } from '../../box/constants/volume-events'
import { VolumeDto } from '../../box/dto/volume.dto'
import { VolumeState } from '../../box/enums/volume-state.enum'
import { BoxDesiredState } from '../../box/enums/box-desired-state.enum'
import { RunnerDto } from '../../box/dto/runner.dto'
import { RunnerState } from '../../box/enums/runner-state.enum'
import { RunnerEvents } from '../../box/constants/runner-events'
import { NotificationEmitter } from './notification-emitter.abstract'
import { SOCKET_IO_REDIS_CLIENT_OPTIONS } from './socket-io-redis-options'
import { UserService } from '../../user/user.service'

// The API's HTTP server also carries the exec attach upgrade, whose handshake
// waits for the Box and the runner. engine.io ends any upgrade outside its own
// path that has written nothing after one second, so that cleanup stays off;
// `main.ts` closes upgrades nobody handles.
@WebSocketGateway({
  path: '/api/socket.io/',
  transports: ['websocket'],
  destroyUpgrade: false,
})
export class NotificationGateway extends NotificationEmitter implements OnGatewayInit, OnModuleInit {
  private readonly logger = new Logger(NotificationGateway.name)

  @WebSocketServer()
  server: Server

  constructor(
    private readonly jwtStrategy: JwtStrategy,
    private readonly apiKeyStrategy: ApiKeyStrategy,
    private readonly organizationUserService: OrganizationUserService,
    @InjectRedis() private readonly redis: Redis,
    private readonly userService: UserService,
  ) {
    super()
  }

  onModuleInit() {
    // @socket.io/redis-emitter and -adapter publish without awaiting the
    // promise, so a rejected publish would be an unhandled rejection — fatal
    // on Node >= 15. SOCKET_IO_REDIS_CLIENT_OPTIONS keeps the publish promises
    // never-rejecting: the null retry limit lets broadcasts queue across
    // failovers and drain on reconnect, and auto-pipelining stays off because
    // a pipelined batch aborted on a partial-reply disconnect rejects
    // immediately regardless of the retry limit.
    const pubClient = this.redis.duplicate(SOCKET_IO_REDIS_CLIENT_OPTIONS)
    const subClient = pubClient.duplicate()
    for (const [role, client] of [
      ['pub', pubClient],
      ['sub', subClient],
    ] as const) {
      client.on('error', (error: Error) =>
        this.logger.warn(`socket.io redis ${role} connection error: ${error.message}`),
      )
    }
    this.server.adapter(createAdapter(pubClient, subClient))
    this.logger.debug('Socket.io initialized with Redis adapter')
  }

  afterInit(server: Server) {
    this.logger.debug('WebSocket Gateway initialized')

    server.use(async (socket: Socket, next) => {
      const token = socket.handshake.auth.token
      if (!token) {
        return next(new UnauthorizedException())
      }

      // Try JWT authentication first
      try {
        const userId = jwtUserId(await this.jwtStrategy.verifyToken(token))
        if (!userId) {
          return next(new UnauthorizedException())
        }
        try {
          if (!(await this.userService.findOne(userId))) return next(new UnauthorizedException())
        } catch (error) {
          this.logger.error('Notification user lookup failed', error)
          // A transport close triggers Socket.IO's retry; finish middleware to clean up the pending socket.
          socket.conn.close()
          return next(new Error('Notification service unavailable'))
        }

        // Join the user room for user scoped notifications
        await socket.join(userId)
        await this.joinOrganizationRoomAsMember(
          socket,
          userId,
          socket.handshake.query.organizationId as string | undefined,
        )

        return next()
      } catch {
        // JWT failed, try API key authentication
      }

      // Try API key authentication
      try {
        const authContext = await this.apiKeyStrategy.validate(token)

        if (isAuthContext(authContext)) {
          // Join the user room for user scoped notifications
          await socket.join(authContext.userId)
          await this.joinOrganizationRoomAsMember(socket, authContext.userId, authContext.organizationId)

          return next()
        }

        return next(new UnauthorizedException())
      } catch {
        return next(new UnauthorizedException())
      }
    })
  }

  // An organization room broadcasts that organization's box, volume and runner
  // events, so a token alone is not enough: the user must be a member.
  private async joinOrganizationRoomAsMember(socket: Socket, userId: string, organizationId: string | undefined) {
    if (!organizationId) {
      return
    }
    let isMember: boolean
    try {
      isMember = await this.organizationUserService.exists(organizationId, userId)
    } catch (error) {
      // A failed lookup is not a failed login: refusing the token would end the
      // connection for good, since the client does not retry a refused handshake.
      this.logger.error(`Failed to check membership of user ${userId} in organization ${organizationId}:`, error)
      return
    }
    if (!isMember) {
      this.logger.warn(`Socket for user ${userId} not joined to organization ${organizationId}: not a member`)
      return
    }
    await socket.join(organizationId)
  }

  emitBoxCreated(box: BoxDto) {
    this.server.to(box.organizationId).emit(BoxEvents.CREATED, box)
  }

  emitBoxStateUpdated(box: BoxDto, oldState: BoxState, newState: BoxState) {
    this.server.to(box.organizationId).emit(BoxEvents.STATE_UPDATED, { box, oldState, newState })
  }

  emitBoxDesiredStateUpdated(box: BoxDto, oldDesiredState: BoxDesiredState, newDesiredState: BoxDesiredState) {
    this.server.to(box.organizationId).emit(BoxEvents.DESIRED_STATE_UPDATED, { box, oldDesiredState, newDesiredState })
  }

  emitVolumeCreated(volume: VolumeDto) {
    this.server.to(volume.organizationId).emit(VolumeEvents.CREATED, volume)
  }

  emitVolumeStateUpdated(volume: VolumeDto, oldState: VolumeState, newState: VolumeState) {
    this.server.to(volume.organizationId).emit(VolumeEvents.STATE_UPDATED, { volume, oldState, newState })
  }

  emitVolumeLastUsedAtUpdated(volume: VolumeDto) {
    this.server.to(volume.organizationId).emit(VolumeEvents.LAST_USED_AT_UPDATED, volume)
  }

  emitRunnerCreated(runner: RunnerDto, organizationId: string | null) {
    if (!organizationId) {
      return
    }
    this.server.to(organizationId).emit(RunnerEvents.CREATED, runner)
  }

  emitRunnerStateUpdated(
    runner: RunnerDto,
    organizationId: string | null,
    oldState: RunnerState,
    newState: RunnerState,
  ) {
    if (!organizationId) {
      return
    }
    this.server.to(organizationId).emit(RunnerEvents.STATE_UPDATED, { runner, oldState, newState })
  }

  emitRunnerUnschedulableUpdated(runner: RunnerDto, organizationId: string | null) {
    if (!organizationId) {
      return
    }
    this.server.to(organizationId).emit(RunnerEvents.UNSCHEDULABLE_UPDATED, runner)
  }

  leaveOrganizationRoom(userId: string, organizationId: string) {
    this.server.in(userId).socketsLeave(organizationId)
  }
}
