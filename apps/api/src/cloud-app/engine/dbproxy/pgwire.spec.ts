import { once } from 'node:events'
import { createServer, type AddressInfo } from 'node:net'
import {
  authenticationOk,
  backendKeyData,
  CANCEL_REQUEST,
  connectUpstream,
  cstrings,
  errorFields,
  errorResponse,
  loginOf,
  message,
  MessageReader,
  readyForQuery,
  sendCancel,
  SSL_REQUEST,
  startupPacket,
  startupParams,
} from './pgwire'

it('declines a PostgreSQL MD5 challenge before sending a password response', async () => {
  const passwordResponse = jest.fn()
  const server = createServer((socket) => {
    socket.once('data', () => {
      const challenge = Buffer.alloc(8)
      challenge.writeInt32BE(5)
      socket.write(message('R', challenge))
      socket.once('data', (data) => {
        passwordResponse(data)
        socket.end()
      })
    })
  })
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  try {
    const login = {
      host: '127.0.0.1',
      port: (server.address() as AddressInfo).port,
      user: 'reader',
      password: 'test-password',
      database: 'postgres',
      tls: false,
    }
    await expect(connectUpstream(login, {})).rejects.toThrow(/unsupported authentication method/)
    expect(passwordResponse).not.toHaveBeenCalled()
  } finally {
    await new Promise<void>((resolve) => server.close(() => resolve()))
  }
})

async function withServer(
  onConnection: (socket: import('node:net').Socket) => void,
  test: (login: ReturnType<typeof loginOf>) => Promise<void>,
) {
  const server = createServer(onConnection)
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  const { port } = server.address() as AddressInfo
  try {
    await test(loginOf(`postgresql://reader:test-value@127.0.0.1:${port}/inventory`))
  } finally {
    await new Promise<void>((resolve) => server.close(() => resolve()))
  }
}

function challenge(code: number, methods = '') {
  const tag = Buffer.alloc(4)
  tag.writeInt32BE(code)
  return message('R', Buffer.concat([tag, Buffer.from(methods)]))
}

it('buffers fragmented startup and message frames without consuming the next frame', () => {
  const raw = startupPacket({ user: 'reader', database: 'inventory', application_name: 'café' })
  const reader = new MessageReader()
  reader.push(raw.subarray(0, 2))
  expect(reader.startup()).toBeNull()
  reader.push(raw.subarray(2, 7))
  expect(reader.startup()).toBeNull()
  const ready = Buffer.from([90, 0, 0, 0, 5, 73])
  reader.push(Buffer.concat([raw.subarray(7), ready.subarray(0, 5)]))
  expect(startupParams(reader.startup()!)).toEqual({ user: 'reader', database: 'inventory', application_name: 'café' })
  expect(reader.next()).toBeNull()
  reader.push(Buffer.concat([ready.subarray(5), Buffer.from('tail')]))
  expect(reader.next()).toEqual({ type: 'Z', body: Buffer.from('I'), raw: ready })
  expect(reader.rest()).toEqual(Buffer.from('tail'))
  expect(reader.rest()).toHaveLength(0)
})

it('sends the configured startup identity and waits for ReadyForQuery after cleartext authentication', async () => {
  const observed = new Map<string, unknown>()
  await withServer(
    (socket) => {
      const reader = new MessageReader()
      let started = false
      socket.on('data', (chunk) => {
        reader.push(chunk)
        if (!started) {
          const startup = reader.startup()
          if (!startup) return
          observed.set('startup', startupParams(startup))
          started = true
          socket.write(challenge(3))
          return
        }
        const reply = reader.next()
        if (!reply) return
        observed.set('reply', [reply.type, cstrings(reply.body)])
        socket.write(
          Buffer.concat([
            authenticationOk(),
            backendKeyData(731, 19),
            message('S', Buffer.from('client_encoding\0UTF8\0')),
            readyForQuery(),
          ]),
        )
      })
    },
    async (login) => {
      const connection = await connectUpstream(login, {
        user: 'other',
        database: 'other',
        application_name: 'inventory-cli',
      })
      try {
        expect(observed.get('startup')).toEqual({
          user: 'reader',
          database: 'inventory',
          application_name: 'inventory-cli',
        })
        expect(observed.get('reply')).toEqual(['p', ['test-value']])
        expect(connection).toMatchObject({ pid: 731, secret: 19, rest: Buffer.alloc(0) })
        expect(connection.greeting.map((frame) => String.fromCharCode(frame[0]))).toEqual(['S', 'Z'])
      } finally {
        connection.socket.destroy()
      }
    },
  )
})

it('keeps the SQLSTATE and hint from a PostgreSQL login rejection', async () => {
  await withServer(
    (socket) => {
      socket.once('data', () =>
        socket.end(
          errorResponse({
            severity: 'FATAL',
            code: '28P01',
            message: 'Login refused',
            hint: 'Check the current password',
          }),
        ),
      )
    },
    async (login) => {
      await expect(connectUpstream(login, {})).rejects.toMatchObject({
        code: '28P01',
        message: 'Login refused',
        fields: { H: 'Check the current password' },
      })
    },
  )
})

it('requires the upstream database to agree to TLS before starting a hosted login', async () => {
  let negotiation: Buffer | undefined
  await withServer(
    (socket) => {
      socket.once('data', (chunk) => {
        negotiation = chunk
        socket.end('N')
      })
    },
    async (login) => {
      await expect(connectUpstream({ ...login, tls: true }, {})).rejects.toThrow('database refused TLS')
      expect(negotiation?.readInt32BE(4)).toBe(SSL_REQUEST)
    },
  )
})

it('reports unsupported SASL mechanisms without sending authentication data', async () => {
  await withServer(
    (socket) => {
      socket.once('data', () => socket.write(challenge(10, 'UNSUPPORTED\0\0')))
    },
    async (login) => {
      await expect(connectUpstream(login, {})).rejects.toThrow('no supported SASL mechanism')
    },
  )
})

it('reports a closed database connection during authentication', async () => {
  await withServer(
    (socket) => {
      socket.once('data', () => socket.end())
    },
    async (login) => {
      await expect(connectUpstream(login, {})).rejects.toThrow('closed the connection during login')
    },
  )
})

it('sends the server-issued backend key when cancelling a query', async () => {
  let record!: (frame: Buffer) => void
  const received = new Promise<Buffer>((resolve) => {
    record = resolve
  })
  await withServer(
    (socket) => {
      socket.once('data', record)
    },
    async (login) => {
      await sendCancel(login, 731, 19)
      const frame = await received
      expect([0, 4, 8, 12].map((offset) => frame.readInt32BE(offset))).toEqual([16, CANCEL_REQUEST, 731, 19])
    },
  )
})

it('requires valid lengths for startup and typed packets and ignores incomplete field pairs', () => {
  const reader = new MessageReader()
  reader.push(Buffer.from([0, 0, 0, 3]))
  expect(() => reader.startup()).toThrow('invalid startup packet')
  reader.rest()
  reader.push(Buffer.from([81, 0, 0, 0, 3]))
  expect(() => reader.next()).toThrow('larger than the proxy accepts')
  expect(startupParams(Buffer.concat([Buffer.alloc(4), Buffer.from('user\0reader\0application_name')]))).toEqual({
    user: 'reader',
  })
  expect(errorFields(Buffer.from('SFATAL\0Mpartial'))).toEqual({ S: 'FATAL' })
  expect(loginOf('postgresql://reader@db.example.test')).toMatchObject({ tls: true, database: 'postgres', port: 5432 })
})

it('bounds an upstream login that accepts TCP but never sends a greeting', async () => {
  await withServer(
    (socket) => socket.resume(),
    async (login) => {
      await expect(connectUpstream(login, {}, 250)).rejects.toThrow('did not complete the login')
    },
  )
})

it('reports refusal to negotiate SASL or a PostgreSQL error after the mechanism is selected', async () => {
  for (const [answer, outcome] of [
    [readyForQuery(), 'unexpected SASL answer'],
    [errorResponse({ code: '28000', severity: 'FATAL', message: 'role is disabled' }), 'role is disabled'],
  ] as const) {
    await withServer(
      (socket) => {
        socket.once('data', () => {
          socket.write(challenge(10, 'SCRAM-SHA-256\0\0'))
          socket.once('data', () => socket.end(answer))
        })
      },
      async (login) => {
        await expect(connectUpstream(login, {})).rejects.toThrow(outcome)
      },
    )
  }
})
