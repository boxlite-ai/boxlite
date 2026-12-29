import { lookup } from 'node:dns/promises'
jest.mock('node:dns/promises', () => ({ ...jest.requireActual('node:dns/promises'), lookup: jest.fn() }))
import nodemailer from 'nodemailer'
import type { Config } from '../config'
import { sendMail, type EmailSender } from './email-sender'

const sender: EmailSender = {
  host: 'mail.example.test',
  port: 587,
  username: 'mailer',
  password: 'test-mail',
  from: 'robot@example.test',
}
const msg = { to: 'visitor@example.test', subject: 'Welcome', text: 'Hello' }
const ctx = { config: {} as Config }
describe('App SMTP delivery', () => {
  afterEach(() => jest.restoreAllMocks())
  function transport() {
    const dnsLookup = jest.mocked(lookup).mockResolvedValue([{ address: '2606:4700:4700::1111', family: 6 }] as never)
    const send = jest.fn().mockResolvedValue(undefined),
      close = jest.fn()
    const create = jest.spyOn(nodemailer, 'createTransport').mockReturnValue({ sendMail: send, close } as never)
    return { dnsLookup, send, close, create }
  }
  it.each([587, 465])('uses the configured TLS mode and DNS name on port %s', async (port) => {
    const { create, send, close } = transport()
    const result = await sendMail(ctx, { ...sender, port }, msg)
    expect(result.ms).toBeGreaterThanOrEqual(0)
    expect(create).toHaveBeenCalledWith(
      expect.objectContaining({
        host: '2606:4700:4700::1111',
        port,
        secure: port === 465,
        requireTLS: port !== 465,
        tls: { servername: 'mail.example.test' },
      }),
    )
    expect(send).toHaveBeenCalledWith({ ...msg, from: sender.from })
    expect(close).toHaveBeenCalledTimes(1)
  })
  it.each([
    ['EAUTH', 'username or password'],
    ['EENVELOPE', 'sender or the recipient'],
    ['ETLS', 'TLS'],
    ['ETIMEDOUT', 'host and port'],
    ['ESOCKET', 'host and port'],
    ['EDNS', 'host and port'],
    ['OTHER', 'sender settings'],
  ])('explains a %s response from the mail provider', async (code, hint) => {
    const { send, close } = transport()
    send.mockRejectedValueOnce({ code, response: 'relay refused' })
    await expect(sendMail(ctx, sender, msg)).rejects.toMatchObject({
      code: 'smtp_error',
      message: expect.stringContaining('relay refused'),
      next: expect.stringContaining(hint),
    })
    expect(close).toHaveBeenCalled()
  })
  it('sends through a public IPv4 server, and through no internal one', async () => {
    const { dnsLookup, create } = transport()
    dnsLookup.mockResolvedValueOnce([{ address: '93.184.216.34', family: 4 }] as never)
    await sendMail(ctx, sender, msg)
    expect(create).toHaveBeenCalledWith(expect.objectContaining({ host: '93.184.216.34' }))
    dnsLookup.mockResolvedValueOnce([{ address: '10.0.0.5', family: 4 }] as never)
    await expect(sendMail(ctx, sender, msg)).rejects.toThrow('not a public address')
  })
  it('reports a missing DNS record and declines an internal mail destination', async () => {
    const { dnsLookup, create } = transport()
    dnsLookup.mockRejectedValueOnce(new Error('not found'))
    await expect(sendMail(ctx, sender, msg)).rejects.toThrow('does not resolve')
    await expect(sendMail(ctx, { ...sender, host: '127.0.0.1' }, msg)).rejects.toThrow('not a public address')
    expect(create).not.toHaveBeenCalled()
  })
})
