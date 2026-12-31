import { proxyCreate, proxyName, proxyPatch, validateProxyCredential } from './proxy-registration.input'

describe('outbound proxy input', () => {
  it.each([
    ['http://EXAMPLE.COM:80/', 'http://example.com'],
    ['https://EXAMPLE.COM:80/', 'https://example.com:80'],
    ['socks5://[2001:0db8::1]:1080/', 'socks5://[2001:db8::1]'],
    ['socks5://BÜCHER.example:0080', 'socks5://xn--bcher-kva.example:80'],
  ])('canonicalizes %s', (url, canonical) => {
    expect(proxyCreate({ name: 'test', url }).url).toBe(canonical)
  })

  it.each([
    'http://proxy.example.com?',
    'http://proxy.example.com#',
    'http://@proxy.example.com',
    'http://proxy.example.com/path',
    'http://proxy.example.com:',
    'http://proxy.example.com:0',
    'http://proxy.example.com:65536',
    'http://proxy.example.com\\path',
    'socks4://proxy.example.com',
  ])('refuses %s', (url) => {
    expect(() => proxyCreate({ name: 'test', url })).toThrow('Invalid proxy URL')
  })

  it.each([{ credential: null }, { url: 'https://proxy.example.com' }])(
    'requires the original registration ID for %j',
    (patch) => {
      const registration_id = '4b54e7ba-87e0-474f-b9a5-2a53d9b1b65f'
      expect(() => proxyPatch(patch)).toThrow()
      expect(() => proxyPatch({ ...patch, registration_id: 'invalid' })).toThrow()
      expect(proxyPatch({ ...patch, registration_id })).toMatchObject({ ...patch, registration_id })
    },
  )

  it('requires an explicit destination and stable identity for secrets', () => {
    const registration_id = '4b54e7ba-87e0-474f-b9a5-2a53d9b1b65f'
    const credential = { username: 'user', password: 'password' }
    const url = 'https://proxy.example.com'
    expect(proxyPatch({ credential, registration_id, url })).toEqual({ credential, registration_id, url })
    for (const body of [
      { credential, registration_id },
      { credential, url },
      { credential, registration_id: 1, url },
      { credential: null },
      { credential, registration_id, url, revision: 1 },
      { credential: { ...credential, username: '' }, registration_id, url },
      null,
      [],
    ])
      expect(() => proxyPatch(body)).toThrow()
    expect(() => proxyCreate({ name: 'test' })).toThrow('Invalid proxy URL')
  })

  it('checks ASCII bytes, final newline, and Basic username colons', () => {
    expect(() => proxyName('test\n')).toThrow('Invalid proxy name')
    const bounded = { username: 'u'.repeat(255), password: 'p'.repeat(255) }
    expect(
      proxyPatch({
        credential: bounded,
        registration_id: '4b54e7ba-87e0-474f-b9a5-2a53d9b1b65f',
        url: 'https://proxy.example.com',
      }).credential,
    ).toEqual(bounded)
    for (const password of ['', 'p'.repeat(256), 'é', 'password\n']) {
      expect(() => proxyPatch({ credential: { username: 'u', password } })).toThrow('Invalid credential.password')
    }
    const credential = { username: 'user:service', password: 'password' }
    expect(() => validateProxyCredential('http://proxy.example.com', credential)).toThrow('Invalid credential.username')
    expect(() => validateProxyCredential('socks5://proxy.example.com', credential)).not.toThrow()
  })
})
