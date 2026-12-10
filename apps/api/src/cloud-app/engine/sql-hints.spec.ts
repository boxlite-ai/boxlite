import { sqlErrorNext, type PgErrorFields } from './sql-hints'

it.each<[PgErrorFields, RegExp]>([
  [{ code: '25006' }, /--write/],
  [{ code: '42P01', message: 'relation "invoices" does not exist' }, /no table invoices/],
  [{ code: '42703', message: 'column "currency" does not exist' }, /no column currency/],
  [{ code: '23505', constraint: 'unique_email', detail: 'Key already exists' }, /unique_email: Key already exists/],
  [{ code: '23503', constraint: 'owner', detail: 'Account is missing' }, /Account is missing.*foreign key owner/],
  [{ code: '23502', column: 'name', table: 'accounts' }, /column name of accounts needs a value/],
  [{ code: '23514', constraint: 'positive', table: 'orders' }, /positive on orders/],
  [{ code: '22P02' }, /cast it or quote it/],
  [{ code: '22007' }, /date/],
  [{ code: '22008' }, /date/],
  [{ code: '42601' }, /error position/],
  [{ code: '42883' }, /argument types/],
  [{ code: '42501' }, /read-only role/],
  [{ code: '57014' }, /time limit/],
  [{ code: '40P01' }, /deadlocked/],
])('provides an actionable next step for $code', (error, hint) => {
  expect(sqlErrorNext(error)).toMatch(hint)
})

it('uses the generic SQL hint for an unrecognized SQLSTATE', () => {
  expect(sqlErrorNext({ code: 'P0001' })).toBeUndefined()
})
