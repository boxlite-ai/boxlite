import { once } from 'node:events'
import { createServer, type AddressInfo } from 'node:net'
import { connectUpstream, message } from './pgwire'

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
