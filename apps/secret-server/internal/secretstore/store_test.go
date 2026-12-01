package secretstore

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"os"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/boxlite-ai/secret-server/internal/database"
	"github.com/boxlite-ai/secret-server/internal/encryption"
	"github.com/boxlite-ai/secret-server/internal/testdb"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgxpool"
)

func TestIntegration(t *testing.T) {
	dsn := os.Getenv("SECRET_TEST_DATABASE_URL")
	if dsn == "" {
		t.Skip("set SECRET_TEST_DATABASE_URL for PostgreSQL tests")
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
	defer cancel()
	admin, err := pgxpool.New(ctx, dsn)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(admin.Close)
	_, testURL := testdb.Create(t, ctx, admin, dsn, false)
	pool, err := pgxpool.New(ctx, testURL)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(pool.Close)
	if err := database.Migrate(ctx, pool); err != nil {
		t.Fatal(err)
	}
	provider, err := encryption.NewEnvKeyProvider("env:test", base64.StdEncoding.EncodeToString(make([]byte, 32)))
	if err != nil {
		t.Fatal(err)
	}
	cipher, err := encryption.NewCipher(provider)
	if err != nil {
		t.Fatal(err)
	}
	const org = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
	const box = "Box123456789"
	secret := func(id, name, value string) Secret {
		t.Helper()
		hosts := []string{"example.com"}
		headers := map[string]string{"Authorization": "Bearer {value}"}
		envelope, err := cipher.Encrypt(ctx, encryption.SecretContext{OrganizationID: org, SecretID: id, Version: 1, Hosts: hosts, Headers: headers}, []byte(value))
		if err != nil {
			t.Fatal(err)
		}
		return Secret{Metadata: Metadata{ID: id, Name: name, NormalizedName: strings.ToUpper(name), Hosts: hosts, Headers: headers, Placeholder: "placeholder", CreatedBy: "user"}, Envelope: envelope}
	}
	first := secret("10000000-0000-4000-8000-000000000001", "FIRST", "one")
	second := secret("10000000-0000-4000-8000-000000000002", "SECOND", "two")
	reject := func(context.Context, int, Secret) error { return errors.New("unexpected existing secret") }
	if _, err := InsertBoxSecrets(ctx, pool, org, box, nil, reject); err == nil {
		t.Fatal("empty transfer accepted")
	}
	result, err := InsertBoxSecrets(ctx, pool, org, box, []Secret{first, second}, reject)
	if err != nil || len(result) != 2 || !result[0].Inserted || !result[1].Inserted {
		t.Fatalf("insert: %+v %v", result, err)
	}
	metadata, err := ReadMetadata(ctx, pool, first.Metadata.ID)
	if err != nil || metadata.ID != first.Metadata.ID || metadata.Name != "FIRST" || metadata.Headers["Authorization"] != "Bearer {value}" {
		t.Fatalf("metadata: %+v %v", metadata, err)
	}
	if _, err := ReadMetadata(ctx, pool, "10000000-0000-4000-8000-000000000099"); !errors.Is(err, pgx.ErrNoRows) {
		t.Fatalf("missing: %v", err)
	}
	seen := 0
	check := func(ctx context.Context, i int, stored Secret) error {
		seen++
		plain, err := cipher.Decrypt(ctx, encryption.SecretContext{OrganizationID: stored.Metadata.OrganizationID, SecretID: stored.Metadata.ID, Version: 1, Hosts: stored.Metadata.Hosts, Headers: stored.Metadata.Headers}, stored.Envelope)
		if err != nil || string(plain) != "one" || i != 0 {
			return errors.New("incorrect stored value")
		}
		clear(plain)
		return nil
	}
	retry := secret("10000000-0000-4000-8000-000000000003", "FIRST", "one")
	result, err = InsertBoxSecrets(ctx, pool, strings.ToUpper(org), box, []Secret{retry}, check)
	if err != nil || seen != 1 || result[0].ID != first.Metadata.ID || result[0].Inserted {
		t.Fatalf("retry: %+v %v", result, err)
	}
	if _, err := InsertBoxSecrets(ctx, pool, "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb", box, []Secret{retry}, check); !errors.Is(err, ErrBoxOrgMismatch) {
		t.Fatalf("organization precedence: %v", err)
	}
	newName := secret("10000000-0000-4000-8000-000000000004", "THIRD", "three")
	if _, err := InsertBoxSecrets(ctx, pool, org, box, []Secret{newName}, check); !errors.Is(err, ErrBoxSecretsExist) {
		t.Fatalf("new name: %v", err)
	}
	conflict := errors.New("payload conflict")
	if _, err := InsertBoxSecrets(ctx, pool, org, box, []Secret{retry}, func(context.Context, int, Secret) error { return conflict }); !errors.Is(err, conflict) {
		t.Fatalf("retry failure: %v", err)
	}
	invalid := second
	invalid.Metadata.ID = "10000000-0000-4000-8000-000000000005"
	invalid.Metadata.Placeholder = ""
	rollbackFirst := secret("10000000-0000-4000-8000-000000000008", "FIRST", "one")
	_, err = InsertBoxSecrets(ctx, pool, org, "Box987654321", []Secret{rollbackFirst, invalid}, reject)
	var pgErr *pgconn.PgError
	if !errors.As(err, &pgErr) || pgErr.ConstraintName != "secret_placeholder_check" {
		t.Fatalf("second insert did not reach placeholder constraint: %v", err)
	}
	var count int
	if err := pool.QueryRow(ctx, "SELECT count(*) FROM secret WHERE box_id=$1", "Box987654321").Scan(&count); err != nil || count != 0 {
		t.Fatalf("rollback left %d rows: %v", count, err)
	}

	// Concurrent first transfers must serialize and return the same stored ID.
	concurrentBox := "Box111111111"
	a := secret("10000000-0000-4000-8000-000000000006", "FIRST", "one")
	b := secret("10000000-0000-4000-8000-000000000007", "FIRST", "one")
	var wg sync.WaitGroup
	results := make(chan []Result, 2)
	errs := make(chan error, 2)
	for _, candidate := range []Secret{a, b} {
		wg.Add(1)
		go func(s Secret) {
			defer wg.Done()
			r, err := InsertBoxSecrets(ctx, pool, org, concurrentBox, []Secret{s}, func(context.Context, int, Secret) error { return nil })
			results <- r
			errs <- err
		}(candidate)
	}
	wg.Wait()
	r1, r2 := <-results, <-results
	if err := <-errs; err != nil {
		t.Fatal(err)
	}
	if err := <-errs; err != nil {
		t.Fatal(err)
	}
	if r1[0].ID != r2[0].ID || r1[0].Inserted == r2[0].Inserted {
		t.Fatalf("concurrent results: %+v %+v", r1, r2)
	}

	lockedBox := "Box222222222"
	guard, err := pool.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer guard.Rollback(context.Background())
	if _, err := guard.Exec(ctx, "SELECT pg_advisory_xact_lock($1, hashtext($2))", boxLockClass, lockedBox); err != nil {
		t.Fatal(err)
	}
	deadline, stop := context.WithTimeout(ctx, 100*time.Millisecond)
	defer stop()
	if _, err := InsertBoxSecrets(deadline, pool, org, lockedBox, []Secret{a}, reject); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("lock wait: %v", err)
	}
	if err := guard.Rollback(ctx); err != nil {
		t.Fatal(err)
	}
	if err := pool.QueryRow(ctx, "SELECT count(*) FROM secret WHERE box_id=$1", lockedBox).Scan(&count); err != nil || count != 0 {
		t.Fatalf("timed-out transfer left %d rows: %v", count, err)
	}

	t.Run("retirement sees a transfer committed during its lock wait", func(t *testing.T) {
		const owner = "Box333333333"
		config := pool.Config()
		config.ConnConfig.RuntimeParams["default_transaction_isolation"] = "repeatable read"
		config.ConnConfig.RuntimeParams["application_name"] = "retire-box-lock-test"
		cleanupPool, err := pgxpool.NewWithConfig(ctx, config)
		if err != nil {
			t.Fatal(err)
		}
		defer cleanupPool.Close()
		ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
		defer cancel()
		observer, err := pool.Acquire(ctx)
		if err != nil {
			t.Fatal(err)
		}
		defer observer.Release()
		writer, err := pool.Begin(ctx)
		if err != nil {
			t.Fatal(err)
		}
		defer writer.Rollback(context.Background())
		if _, err := writer.Exec(ctx, "SELECT pg_advisory_xact_lock($1, hashtext($2))", boxLockClass, owner); err != nil {
			t.Fatal(err)
		}
		s := secret("10000000-0000-4000-8000-000000000013", "PRIVATE", "value")
		_, err = writer.Exec(ctx, `INSERT INTO secret
			(id, organization_id, scope, box_id, name, name_normalized, ciphertext, encrypted_dek, key_id, hosts, headers, placeholder, created_by)
			VALUES ($1, $2, 'box', $3, $4, $4, $5, $6, $7, $8, $9, $10, $11)`,
			s.Metadata.ID, org, owner, s.Metadata.Name, s.Envelope.Ciphertext, s.Envelope.WrappedDEK.Ciphertext,
			s.Envelope.WrappedDEK.KeyID, s.Metadata.Hosts, s.Metadata.Headers, s.Metadata.Placeholder, s.Metadata.CreatedBy)
		if err != nil {
			t.Fatal(err)
		}
		done := make(chan error, 1)
		go func() { done <- RetireBoxSecrets(ctx, cleanupPool, org, owner) }()
		for {
			var blocked bool
			err := observer.QueryRow(ctx, `SELECT EXISTS (
				SELECT FROM pg_stat_activity WHERE datname=current_database() AND application_name='retire-box-lock-test'
				AND wait_event='advisory' AND $1 = ANY(pg_blocking_pids(pid)))`, int32(writer.Conn().PgConn().PID())).Scan(&blocked)
			if err != nil {
				t.Fatal(err)
			}
			if blocked {
				break
			}
			select {
			case err := <-done:
				t.Fatalf("retirement finished before waiting for the writer: %v", err)
			case <-ctx.Done():
				t.Fatal("retirement did not reach the writer's lock")
			case <-time.After(10 * time.Millisecond):
			}
		}
		if err := writer.Commit(ctx); err != nil {
			t.Fatal(err)
		}
		if err := <-done; err != nil {
			t.Fatal(err)
		}
		var remaining int
		var retired bool
		err = observer.QueryRow(ctx, `SELECT
			(SELECT count(*) FROM secret WHERE organization_id=$1 AND box_id=$2 AND scope='box'),
			EXISTS (SELECT FROM retired_box_secret_owner WHERE organization_id=$1 AND box_id=$2)`, org, owner).Scan(&remaining, &retired)
		if err != nil {
			t.Fatal(err)
		}
		if remaining != 0 || !retired {
			t.Fatalf("committed retirement: private rows=%d, retired=%t; want 0, true", remaining, retired)
		}
	})

	t.Run("retirement rolls back on lock timeout and can be retried", func(t *testing.T) {
		const owner = "Box444444444"
		value := secret("10000000-0000-4000-8000-000000000014", "PRIVATE", "value")
		if _, err := InsertBoxSecrets(ctx, pool, org, owner, []Secret{value}, reject); err != nil {
			t.Fatal(err)
		}
		config := pool.Config()
		config.ConnConfig.RuntimeParams["lock_timeout"] = "150ms"
		cleanup, err := pgxpool.NewWithConfig(ctx, config)
		if err != nil {
			t.Fatal(err)
		}
		defer cleanup.Close()
		checkState := func(t *testing.T, wantSecret, wantRetired bool) {
			t.Helper()
			var present, retired bool
			err := pool.QueryRow(ctx, `SELECT EXISTS (SELECT FROM secret WHERE id=$1),
				EXISTS (SELECT FROM retired_box_secret_owner WHERE organization_id=$2 AND box_id=$3)`,
				value.Metadata.ID, org, owner).Scan(&present, &retired)
			if err != nil || present != wantSecret || retired != wantRetired {
				t.Fatalf("secret present=%t, retired=%t, error=%v; want %t, %t", present, retired, err, wantSecret, wantRetired)
			}
		}
		for _, tc := range []struct {
			name, lock string
			args       []any
		}{
			{"Box lock", "SELECT pg_advisory_xact_lock($1, hashtext($2))", []any{boxLockClass, owner}},
			{"retirement marker", "LOCK TABLE retired_box_secret_owner IN SHARE MODE", nil},
			{"ciphertext delete", "LOCK TABLE secret IN SHARE MODE", nil},
		} {
			t.Run(tc.name, func(t *testing.T) {
				blocker, err := pool.Begin(ctx)
				if err != nil {
					t.Fatal(err)
				}
				defer blocker.Rollback(ctx)
				if _, err := blocker.Exec(ctx, tc.lock, tc.args...); err != nil {
					t.Fatal(err)
				}
				err = RetireBoxSecrets(ctx, cleanup, org, owner)
				var pgErr *pgconn.PgError
				if !errors.As(err, &pgErr) || pgErr.Code != "55P03" {
					t.Fatalf("retirement error = %v, want lock timeout", err)
				}
				checkState(t, true, false)
			})
		}
		if err := RetireBoxSecrets(ctx, pool, org, owner); err != nil {
			t.Fatal(err)
		}
		checkState(t, false, true)
	})

	t.Run("canceled transfer cannot begin", func(t *testing.T) {
		canceled, cancel := context.WithCancel(ctx)
		cancel()
		results, err := InsertBoxSecrets(canceled, pool, org, lockedBox, []Secret{a}, reject)
		if results != nil || !errors.Is(err, context.Canceled) || !strings.HasPrefix(err.Error(), "begin transfer:") {
			t.Fatalf("canceled transfer = %v, %v", results, err)
		}
	})

	t.Run("unavailable schema fails before inserting", func(t *testing.T) {
		config := pool.Config()
		config.ConnConfig.RuntimeParams["search_path"] = "pg_catalog"
		unavailable, err := pgxpool.NewWithConfig(ctx, config)
		if err != nil {
			t.Fatal(err)
		}
		defer unavailable.Close()
		results, err := InsertBoxSecrets(ctx, unavailable, org, lockedBox, []Secret{a}, reject)
		var pgErr *pgconn.PgError
		if results != nil || !errors.As(err, &pgErr) || pgErr.Code != "42P01" || !strings.HasPrefix(err.Error(), "read box secrets:") {
			t.Fatalf("unavailable schema = %v, %v, want undefined table", results, err)
		}
	})

	t.Run("malformed stored headers fail lookup and retry", func(t *testing.T) {
		const badBox = "Box666666666"
		const badID = "10000000-0000-4000-8000-000000000010"
		_, err := pool.Exec(ctx, `INSERT INTO secret
			(id, organization_id, scope, box_id, name, name_normalized, ciphertext, encrypted_dek, key_id, hosts, headers, placeholder, created_by)
			VALUES ($1, $2, 'box', $3, 'FIRST', 'FIRST', $4, $5, $6, ARRAY['example.com'], '{"Authorization":123}', 'placeholder', 'user')`,
			badID, org, badBox, first.Envelope.Ciphertext, first.Envelope.WrappedDEK.Ciphertext, first.Envelope.WrappedDEK.KeyID)
		if err != nil {
			t.Fatal(err)
		}
		var invalidHeaders *json.UnmarshalTypeError
		if _, err := ReadMetadata(ctx, pool, badID); !errors.As(err, &invalidHeaders) {
			t.Fatalf("metadata error = %v, want malformed stored headers", err)
		}
		results, err := InsertBoxSecrets(ctx, pool, org, badBox, []Secret{retry}, reject)
		if results != nil || !errors.As(err, &invalidHeaders) {
			t.Fatalf("retry = %v, %v, want malformed stored headers", results, err)
		}
		var gotID string
		if err := pool.QueryRow(ctx, "SELECT id::text FROM secret WHERE box_id=$1", badBox).Scan(&gotID); err != nil || gotID != badID {
			t.Fatalf("original secret after rejected retry = %q, %v", gotID, err)
		}
	})

	t.Run("retry lookup preserves the missing row error", func(t *testing.T) {
		tx, err := pool.Begin(ctx)
		if err != nil {
			t.Fatal(err)
		}
		defer tx.Rollback(ctx)
		if _, err := readExisting(ctx, tx, box, "MISSING"); !errors.Is(err, pgx.ErrNoRows) || !strings.HasPrefix(err.Error(), "read existing secret:") {
			t.Fatalf("retry lookup error = %v, want wrapped missing row error", err)
		}
	})

	t.Run("deferred validation failure rolls back the batch", func(t *testing.T) {
		const commitBox = "Box777777777"
		if _, err := pool.Exec(ctx, `CREATE FUNCTION reject_secret_commit() RETURNS trigger LANGUAGE plpgsql AS $$
			BEGIN RAISE check_violation USING MESSAGE = 'deferred validation failed'; END $$;
			CREATE CONSTRAINT TRIGGER reject_secret_commit AFTER INSERT ON secret DEFERRABLE INITIALLY DEFERRED
			FOR EACH ROW WHEN (NEW.box_id = 'Box777777777') EXECUTE FUNCTION reject_secret_commit()`); err != nil {
			t.Fatal(err)
		}
		batch := []Secret{
			secret("10000000-0000-4000-8000-000000000011", "FIRST", "one"),
			secret("10000000-0000-4000-8000-000000000012", "SECOND", "two"),
		}
		results, err := InsertBoxSecrets(ctx, pool, org, commitBox, batch, reject)
		var pgErr *pgconn.PgError
		if results != nil || !errors.As(err, &pgErr) || pgErr.Code != "23514" || !strings.HasPrefix(err.Error(), "commit transfer:") {
			t.Fatalf("deferred failure = %v, %v, want commit check violation", results, err)
		}
		var count int
		if err := pool.QueryRow(ctx, "SELECT count(*) FROM secret WHERE box_id=$1", commitBox).Scan(&count); err != nil || count != 0 {
			t.Fatalf("failed commit persisted %d rows: %v", count, err)
		}
	})
}
