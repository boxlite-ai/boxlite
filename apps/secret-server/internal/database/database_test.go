package database

import (
	"bytes"
	"context"
	"encoding/base64"
	"errors"
	"fmt"
	"io/fs"
	urlpkg "net/url"
	"os"
	"os/exec"
	"strings"
	"sync"
	"testing"
	"testing/fstest"
	"time"

	"github.com/boxlite-ai/secret-server/internal/encryption"
	"github.com/boxlite-ai/secret-server/internal/testdb"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgxpool"
	"github.com/jackc/pgx/v5/stdlib"
	"github.com/pressly/goose/v3"
	"github.com/pressly/goose/v3/lock"
)

func TestSchemaVersionMatchesEmbeddedMigrations(t *testing.T) {
	paths, err := fs.Glob(migrationFiles, "migrations/*.sql")
	if err != nil || len(paths) == 0 {
		t.Fatalf("embedded migrations: %v, %v", paths, err)
	}
	var latest int64
	for _, path := range paths {
		version, err := goose.NumericComponent(path)
		if err != nil {
			t.Fatal(err)
		}
		if version > latest {
			latest = version
		}
	}
	if latest != schemaVersion {
		t.Fatalf("latest embedded migration = %d, schemaVersion = %d", latest, schemaVersion)
	}
}

func TestNormalizeName(t *testing.T) {
	for _, tc := range []struct {
		input, want string
		valid       bool
	}{
		{"open-ai", "OPEN_AI", true}, {"AZ09_", "AZ09_", true}, {"café", "CAF_", true}, {"", "", false},
		{strings.Repeat("a", 64), strings.Repeat("A", 64), true}, {strings.Repeat("a", 65), "", false},
		{"\xff", "", false}, {"a\x00b", "", false},
	} {
		got, err := NormalizeName(tc.input)
		if (err == nil) != tc.valid || got != tc.want {
			t.Errorf("NormalizeName(%q) = %q, %v", tc.input, got, err)
		}
	}
}

func TestIntegration(t *testing.T) {
	url := os.Getenv("SECRET_TEST_DATABASE_URL")
	if url == "" {
		t.Skip("set SECRET_TEST_DATABASE_URL to run PostgreSQL integration tests")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	config, err := pgxpool.ParseConfig(url)
	if err != nil {
		t.Fatal(err)
	}
	admin, err := pgxpool.NewWithConfig(ctx, config)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(admin.Close)
	t.Run("upgrade populated version one", func(t *testing.T) {
		_, dsn := testdb.Create(t, ctx, admin, url, false)
		legacyPool, err := pgxpool.New(ctx, dsn)
		if err != nil {
			t.Fatal(err)
		}
		defer legacyPool.Close()
		initial, err := migrationFiles.ReadFile("migrations/00001_initial.sql")
		if err != nil {
			t.Fatal(err)
		}
		bridge := stdlib.OpenDBFromPool(legacyPool)
		provider, err := goose.NewProvider(goose.DialectPostgres, bridge, fstest.MapFS{"00001_initial.sql": &fstest.MapFile{Data: initial}})
		if err != nil {
			t.Fatal(err)
		}
		if _, err = provider.Up(ctx); err != nil {
			t.Fatal(err)
		}
		bridge.Close()
		if _, err = legacyPool.Exec(ctx, "INSERT INTO secret_access_log(result) VALUES ($1)", "ok"); err != nil {
			t.Fatal(err)
		}
		if err = Migrate(ctx, legacyPool); err != nil {
			t.Fatal(err)
		}
		var count int
		if err = legacyPool.QueryRow(ctx, "SELECT count(*) FROM secret_access_log WHERE result=$1", "ok").Scan(&count); err != nil || count != 1 {
			t.Fatalf("preserved rows %d %v", count, err)
		}
		for _, result := range []string{"api_unavailable", "scope_mismatch", "store_unavailable", "attestation_unavailable"} {
			if _, err = legacyPool.Exec(ctx, "INSERT INTO secret_access_log(result) VALUES ($1)", result); err != nil {
				t.Fatal(err)
			}
		}
	})
	t.Run("temporary database URL supports pool options", func(t *testing.T) {
		parsed, err := urlpkg.Parse(url)
		if err != nil {
			t.Fatal(err)
		}
		query := parsed.Query()
		query.Set("pool_max_conns", "8")
		parsed.RawQuery = query.Encode()
		name, dsn := testdb.Create(t, ctx, admin, parsed.String(), false)
		pool, err := pgxpool.New(ctx, dsn)
		if err != nil {
			t.Fatal(err)
		}
		defer pool.Close()
		var actual string
		if err := pool.QueryRow(ctx, "SELECT current_database()").Scan(&actual); err != nil || actual != name {
			t.Fatalf("connected to %q, %v; want temporary database %q", actual, err, name)
		}
		if pool.Config().MaxConns != 8 {
			t.Fatalf("maximum pool connections = %d; want 8", pool.Config().MaxConns)
		}
	})
	t.Run("temporary database URL ignores conflicting query parameters", func(t *testing.T) {
		for _, param := range []string{"dbname", "database"} {
			t.Run(param, func(t *testing.T) {
				parsed, err := urlpkg.Parse(url)
				if err != nil {
					t.Fatal(err)
				}
				query := parsed.Query()
				query.Set(param, config.ConnConfig.Database)
				parsed.RawQuery = query.Encode()
				name, dsn := testdb.Create(t, ctx, admin, parsed.String(), false)
				connection, err := pgxpool.New(ctx, dsn)
				if err != nil {
					t.Fatal(err)
				}
				defer connection.Close()
				var actual string
				if err := connection.QueryRow(ctx, "SELECT current_database()").Scan(&actual); err != nil {
					t.Fatal(err)
				}
				if actual != name {
					t.Fatalf("connected to %q; want temporary database %q", actual, name)
				}
			})
		}
	})
	t.Run("canary enrollment verifies persisted value", func(t *testing.T) {
		for _, action := range []string{"skip", "corrupt"} {
			t.Run(action, func(t *testing.T) {
				_, dsn := testdb.Create(t, ctx, admin, url, false)
				p, err := pgxpool.New(ctx, dsn)
				if err != nil {
					t.Fatal(err)
				}
				defer p.Close()
				if err := Migrate(ctx, p); err != nil {
					t.Fatal(err)
				}
				body := "RETURN NULL;"
				if action == "corrupt" {
					body = "NEW.ciphertext := decode('00','hex'); RETURN NEW;"
				}
				_, err = p.Exec(ctx, "CREATE FUNCTION alter_canary() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN "+body+" END $$; CREATE TRIGGER alter_canary BEFORE INSERT ON key_verification_canary FOR EACH ROW EXECUTE FUNCTION alter_canary()")
				if err != nil {
					t.Fatal(err)
				}
				if err := VerifyKey(ctx, p, testCipher(t, 1)); err == nil {
					t.Fatal("enrollment succeeded without a valid persisted canary")
				}
				var count int
				if err := p.QueryRow(ctx, "SELECT count(*) FROM key_verification_canary").Scan(&count); err != nil || count != 0 {
					t.Fatalf("canary after failed enrollment = %d, %v; want 0", count, err)
				}
			})
		}
	})
	t.Run("rollback and unlock cleanup are bounded", func(t *testing.T) {
		t.Run("rollback", func(t *testing.T) { testRollbackCleanup(t, ctx, admin, url) })
		t.Run("migration unlock", func(t *testing.T) { testMigrationUnlockCleanup(t, ctx, admin, url) })
	})
	t.Run("initialize migrates and enrolls key", func(t *testing.T) {
		name, _ := testdb.Create(t, ctx, admin, url, false)
		initConfig := config.Copy()
		initConfig.ConnConfig.Database = name
		initPool, err := pgxpool.NewWithConfig(ctx, initConfig)
		if err != nil {
			t.Fatal(err)
		}
		defer initPool.Close()
		canceled, cancel := context.WithCancel(ctx)
		cancel()
		if err := Initialize(canceled, initPool, nil); err == nil || !errors.Is(err, context.Canceled) {
			t.Fatalf("canceled initialization = %v; want canceled migration", err)
		}
		var relation *string
		if err := initPool.QueryRow(ctx, "SELECT to_regclass('key_verification_canary')::text").Scan(&relation); err != nil || relation != nil {
			t.Fatalf("canary table after canceled migration = %v, %v; want absent", relation, err)
		}
		cipher := testCipher(t, 1)
		if err := Initialize(ctx, initPool, cipher); err != nil {
			t.Fatal(err)
		}
		var version int64
		if err := initPool.QueryRow(ctx, "SELECT max(version_id) FROM goose_db_version WHERE is_applied").Scan(&version); err != nil || version != schemaVersion {
			t.Fatalf("schema version = %d, %v; want %d", version, err, schemaVersion)
		}
		var count int
		if err := initPool.QueryRow(ctx, "SELECT count(*) FROM key_verification_canary").Scan(&count); err != nil || count != 1 {
			t.Fatalf("canary count = %d, %v; want 1", count, err)
		}
		if err := VerifyKey(ctx, initPool, cipher); err != nil {
			t.Fatalf("verify enrolled canary: %v", err)
		}
	})
	t.Run("reject non-UTF8 database", func(t *testing.T) {
		name, _ := testdb.Create(t, ctx, admin, url, true)
		asciiConfig := config.Copy()
		asciiConfig.ConnConfig.Database = name
		asciiPool, err := pgxpool.NewWithConfig(ctx, asciiConfig)
		if err != nil {
			t.Fatal(err)
		}
		defer asciiPool.Close()
		if err := Migrate(ctx, asciiPool); err == nil || !strings.Contains(err.Error(), "requires a UTF8 database") {
			t.Fatalf("non-UTF8 database migration = %v; want encoding error", err)
		}
	})
	name, _ := testdb.Create(t, ctx, admin, url, false)
	config.ConnConfig.Database = name
	pool, err := pgxpool.NewWithConfig(ctx, config)
	if err != nil {
		t.Fatal(err)
	}
	defer pool.Close()
	if !t.Run("lock cancellation and migration failure", func(t *testing.T) {
		held, err := pool.Acquire(ctx)
		if err != nil {
			t.Fatal(err)
		}
		defer held.Release()
		if _, err := held.Exec(ctx, `SELECT pg_advisory_lock($1)`, lock.DefaultLockID); err != nil {
			t.Fatal(err)
		}
		blocked, stop := context.WithTimeout(ctx, 300*time.Millisecond)
		err = Migrate(blocked, pool)
		stop()
		if !errors.Is(err, context.DeadlineExceeded) {
			t.Errorf("migration lock wait = %v; want context deadline exceeded", err)
		}
		if _, err := held.Exec(ctx, `SELECT pg_advisory_unlock($1)`, lock.DefaultLockID); err != nil {
			t.Fatal(err)
		}
		if _, err := pool.Exec(ctx, `CREATE TABLE secret (id integer)`); err != nil {
			t.Fatal(err)
		}
		if err := Migrate(ctx, pool); err == nil {
			t.Fatal("migration unexpectedly succeeded with a conflicting table")
		}
		if _, err := pool.Exec(ctx, `DROP TABLE secret`); err != nil {
			t.Fatal(err)
		}
	}) {
		return
	}

	if !t.Run("concurrent migrations and newer schema", func(t *testing.T) {
		_, databaseURL := testdb.Create(t, ctx, admin, url, false)
		concurrentPool, err := pgxpool.New(ctx, databaseURL)
		if err != nil {
			t.Fatal(err)
		}
		defer concurrentPool.Close()
		var existing *string
		if err := concurrentPool.QueryRow(ctx, "SELECT to_regclass('goose_db_version')::text").Scan(&existing); err != nil {
			t.Fatal(err)
		}
		if existing != nil {
			t.Fatal("concurrent initialization did not start with an empty database")
		}
		var processes [2]*exec.Cmd
		var output [2]bytes.Buffer
		for i := range processes {
			processes[i] = exec.CommandContext(ctx, os.Args[0], "-test.run=^TestMigrationProcess$")
			processes[i].Env = append(os.Environ(), "SECRET_MIGRATION_PROCESS_URL="+databaseURL)
			processes[i].Stdout = &output[i]
			processes[i].Stderr = &output[i]
			if err := processes[i].Start(); err != nil {
				t.Fatal(err)
			}
			process := processes[i]
			t.Cleanup(func() {
				if process.ProcessState == nil {
					_ = process.Process.Kill()
					_ = process.Wait()
				}
			})
		}
		for i, process := range processes {
			if err := process.Wait(); err != nil {
				t.Errorf("migration process %d: %v\n%s", i, err, output[i].String())
			}
		}
		if t.Failed() {
			return
		}
		var count int
		if err := concurrentPool.QueryRow(ctx, "SELECT count(*) FROM key_verification_canary").Scan(&count); err != nil || count != 1 {
			t.Fatalf("concurrent initialization canary count = %d, %v; want 1", count, err)
		}
		if err := Migrate(ctx, pool); err != nil {
			t.Fatal(err)
		}
		if _, err := pool.Exec(ctx, `INSERT INTO goose_db_version (version_id, is_applied) VALUES ($1, true)`, schemaVersion+1); err != nil {
			t.Fatal(err)
		}
		if err := Migrate(ctx, pool); err != nil {
			t.Fatalf("older binary with newer schema: %v", err)
		}
	}) {
		return
	}

	cipher := testCipher(t, 1)
	t.Run("canary lock timeout rolls back", func(t *testing.T) {
		if _, err := pool.Exec(ctx, "DELETE FROM key_verification_canary"); err != nil {
			t.Fatal(err)
		}
		guard, err := pool.Begin(ctx)
		if err != nil {
			t.Fatal(err)
		}
		defer guard.Rollback(context.Background())
		if _, err := guard.Exec(ctx, "SELECT pg_advisory_xact_lock($1)", canaryLock); err != nil {
			t.Fatal(err)
		}
		blocked, cancel := context.WithTimeout(ctx, 300*time.Millisecond)
		defer cancel()
		err = VerifyKey(blocked, pool, cipher)
		if !errors.Is(err, context.DeadlineExceeded) || !strings.Contains(err.Error(), "lock key verification") {
			t.Fatalf("canary lock wait = %v; want lock deadline exceeded", err)
		}
		var count int
		if err := pool.QueryRow(ctx, "SELECT count(*) FROM key_verification_canary").Scan(&count); err != nil || count != 0 {
			t.Fatalf("canary count after lock timeout = %d, %v", count, err)
		}
	})
	t.Run("canary read failure is not enrollment", func(t *testing.T) {
		if _, err := pool.Exec(ctx, "ALTER TABLE key_verification_canary RENAME TO unavailable_canary"); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() {
			if _, err := pool.Exec(context.Background(), "ALTER TABLE unavailable_canary RENAME TO key_verification_canary"); err != nil {
				t.Error(err)
			}
		})
		err := VerifyKey(ctx, pool, cipher)
		if err == nil || !strings.Contains(err.Error(), "read key canary") {
			t.Fatalf("canary read failure = %v", err)
		}
		var count int
		if err := pool.QueryRow(ctx, "SELECT count(*) FROM unavailable_canary").Scan(&count); err != nil || count != 0 {
			t.Fatalf("canary count after read failure = %d, %v", count, err)
		}
	})
	t.Run("canary encryption failure rolls back", func(t *testing.T) {
		unavailable, err := encryption.NewCipher(unavailableProvider{})
		if err != nil {
			t.Fatal(err)
		}
		err = VerifyKey(ctx, pool, unavailable)
		if !errors.Is(err, encryption.ErrProviderUnavailable) || !strings.Contains(err.Error(), "encrypt key canary") {
			t.Fatalf("canary encryption failure = %v", err)
		}
		var count int
		if err := pool.QueryRow(ctx, "SELECT count(*) FROM key_verification_canary").Scan(&count); err != nil || count != 0 {
			t.Fatalf("canary count after encryption failure = %d, %v", count, err)
		}
	})
	t.Run("key verification rejects invalid inputs", func(t *testing.T) {
		if err := VerifyKey(ctx, pool, nil); err == nil || !strings.Contains(err.Error(), "cipher is nil") {
			t.Fatalf("nil cipher = %v", err)
		}
		canceled, cancel := context.WithCancel(ctx)
		cancel()
		if err := VerifyKey(canceled, pool, cipher); err == nil || !strings.Contains(err.Error(), "begin key verification") || !errors.Is(err, context.Canceled) {
			t.Fatalf("canceled key verification = %v", err)
		}
	})
	t.Run("canary plaintext mismatch", func(t *testing.T) {
		if _, err := pool.Exec(ctx, "DELETE FROM key_verification_canary WHERE id = 1"); err != nil {
			t.Fatal(err)
		}
		envelope, err := cipher.Encrypt(ctx, canaryContext, []byte("different plaintext"))
		if err != nil {
			t.Fatal(err)
		}
		_, err = pool.Exec(ctx, "INSERT INTO key_verification_canary (id, ciphertext, encrypted_dek, key_id) VALUES (1, $1, $2, $3)", envelope.Ciphertext, envelope.WrappedDEK.Ciphertext, envelope.WrappedDEK.KeyID)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() {
			if _, err := pool.Exec(context.Background(), "DELETE FROM key_verification_canary WHERE id = 1"); err != nil {
				t.Error(err)
			}
		})
		if err := VerifyKey(ctx, pool, cipher); err == nil || !strings.Contains(err.Error(), "key canary plaintext mismatch") {
			t.Fatalf("mismatched plaintext = %v", err)
		}
	})
	if !t.Run("canary insertion failure identifies operation", func(t *testing.T) {
		if _, err := pool.Exec(ctx, "DELETE FROM key_verification_canary"); err != nil {
			t.Fatal(err)
		}
		_, err := pool.Exec(ctx, `CREATE FUNCTION reject_canary_insert() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected failure'; END $$`)
		if err != nil {
			t.Fatal(err)
		}
		defer pool.Exec(context.Background(), "DROP FUNCTION reject_canary_insert()")
		if _, err := pool.Exec(ctx, "CREATE TRIGGER reject_canary_insert BEFORE INSERT ON key_verification_canary FOR EACH ROW EXECUTE FUNCTION reject_canary_insert()"); err != nil {
			t.Fatal(err)
		}
		defer pool.Exec(context.Background(), "DROP TRIGGER reject_canary_insert ON key_verification_canary")
		err = VerifyKey(ctx, pool, cipher)
		if err == nil || !strings.Contains(err.Error(), "insert key canary") {
			t.Fatalf("insertion error = %v", err)
		}
	}) {
		return
	}
	t.Run("canary commit failure rolls back enrollment", func(t *testing.T) {
		if _, err := pool.Exec(ctx, `CREATE FUNCTION reject_canary_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'deferred failure'; END $$`); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() {
			if _, err := pool.Exec(context.Background(), "DROP FUNCTION reject_canary_commit() CASCADE"); err != nil {
				t.Error(err)
			}
		})
		if _, err := pool.Exec(ctx, `CREATE CONSTRAINT TRIGGER reject_canary_commit AFTER INSERT ON key_verification_canary DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_canary_commit()`); err != nil {
			t.Fatal(err)
		}
		err := VerifyKey(ctx, pool, cipher)
		if err == nil || !strings.Contains(err.Error(), "commit key verification") {
			t.Fatalf("commit error = %v", err)
		}
		var count int
		if err := pool.QueryRow(ctx, "SELECT count(*) FROM key_verification_canary").Scan(&count); err != nil || count != 0 {
			t.Fatalf("canary count after failed commit = %d, %v; want 0", count, err)
		}
	})
	t.Run("invalid existing secret headers prevent enrollment", func(t *testing.T) {
		id := "20000000-0000-0000-0000-000000000006"
		_, err := pool.Exec(ctx, `INSERT INTO secret(id,organization_id,scope,name,name_normalized,ciphertext,encrypted_dek,key_id,hosts,headers,placeholder,created_by) VALUES ($1,'10000000-0000-0000-0000-000000000001','org','bad_headers','BAD_HEADERS','x','y','env:key',ARRAY['host'],'{"Authorization":123}','p','test')`, id)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() {
			if _, err := pool.Exec(context.Background(), "DELETE FROM secret WHERE id=$1", id); err != nil {
				t.Error(err)
			}
		})
		err = VerifyKey(ctx, pool, cipher)
		if err == nil || !strings.Contains(err.Error(), "decode existing secret headers") {
			t.Fatalf("invalid headers error = %v", err)
		}
		var count int
		if err := pool.QueryRow(ctx, "SELECT count(*) FROM key_verification_canary").Scan(&count); err != nil || count != 0 {
			t.Fatalf("canary count after invalid headers = %d, %v; want 0", count, err)
		}
	})
	if !t.Run("concurrent canary enrollment with repeatable read default", func(t *testing.T) {
		if _, err := pool.Exec(ctx, "DELETE FROM key_verification_canary"); err != nil {
			t.Fatal(err)
		}
		guard, err := pool.Begin(ctx)
		if err != nil {
			t.Fatal(err)
		}
		defer guard.Rollback(context.Background())
		if _, err := guard.Exec(ctx, "SELECT pg_advisory_xact_lock($1)", canaryLock); err != nil {
			t.Fatal(err)
		}
		repeatable := config.Copy()
		repeatable.ConnConfig.RuntimeParams["default_transaction_isolation"] = "repeatable read"
		repeatable.ConnConfig.RuntimeParams["application_name"] = "secret-canary-isolation-test"
		isolated, err := pgxpool.NewWithConfig(ctx, repeatable)
		if err != nil {
			t.Fatal(err)
		}
		defer isolated.Close()
		workersCtx, stopWorkers := context.WithCancel(ctx)
		defer stopWorkers()
		results := make(chan error, 2)
		for range 2 {
			go func() { results <- VerifyKey(workersCtx, isolated, cipher) }()
		}
		for {
			var count int
			if err := admin.QueryRow(ctx, "SELECT count(*) FROM pg_stat_activity WHERE datname=$1 AND application_name=$2 AND wait_event='advisory'", name, "secret-canary-isolation-test").Scan(&count); err != nil {
				t.Fatal(err)
			}
			if count == 2 {
				break
			}
			select {
			case <-ctx.Done():
				t.Fatal("canary transactions did not reach lock")
			case <-time.After(20 * time.Millisecond):
			}
		}
		if err := guard.Commit(ctx); err != nil {
			t.Fatal(err)
		}
		for range 2 {
			if err := <-results; err != nil {
				t.Errorf("concurrent key verification: %v", err)
			}
		}
	}) {
		return
	}
	if !t.Run("canary verification and recovery", func(t *testing.T) {
		var wg sync.WaitGroup
		for range 2 {
			wg.Add(1)
			go func() {
				defer wg.Done()
				errs2 := VerifyKey(ctx, pool, cipher)
				if errs2 != nil {
					t.Error(errs2)
				}
			}()
		}
		wg.Wait()
		if err := VerifyKey(ctx, pool, testCipher(t, 2)); err == nil {
			t.Error("different key accepted")
		}
		if _, err := pool.Exec(ctx, "UPDATE key_verification_canary SET ciphertext = decode('00','hex')"); err != nil {
			t.Fatal(err)
		}
		if err := VerifyKey(ctx, pool, cipher); err == nil {
			t.Error("corrupt canary accepted")
		}
		if _, err := pool.Exec(ctx, "DELETE FROM key_verification_canary"); err != nil {
			t.Fatal(err)
		}
		if err := VerifyKey(ctx, pool, cipher); err != nil {
			t.Fatal(err)
		}
	}) {
		return
	}

	t.Run("existing secret read failure prevents canary enrollment", func(t *testing.T) {
		if _, err := pool.Exec(ctx, "DELETE FROM key_verification_canary"); err != nil {
			t.Fatal(err)
		}
		identity := encryption.SecretContext{OrganizationID: "10000000-0000-0000-0000-000000000001", SecretID: "20000000-0000-0000-0000-000000000005", Version: 1, Hosts: []string{"host"}, Headers: map[string]string{"Authorization": "Bearer {value}"}}
		envelope, err := cipher.Encrypt(ctx, identity, []byte("existing secret"))
		if err != nil {
			t.Fatal(err)
		}
		_, err = pool.Exec(ctx, `INSERT INTO secret(id,organization_id,scope,name,name_normalized,ciphertext,encrypted_dek,key_id,hosts,headers,placeholder,created_by) VALUES ($1,$2,'org','existing','EXISTING',$3,$4,$5,ARRAY['host'],'{"Authorization":"Bearer {value}"}','p','test')`, identity.SecretID, identity.OrganizationID, envelope.Ciphertext, envelope.WrappedDEK.Ciphertext, envelope.WrappedDEK.KeyID)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() {
			if _, err := pool.Exec(context.Background(), "DELETE FROM secret WHERE id=$1", identity.SecretID); err != nil {
				t.Error(err)
			}
		})
		if _, err := pool.Exec(ctx, "ALTER TABLE secret RENAME TO unavailable_secret"); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() {
			if _, err := pool.Exec(context.Background(), "ALTER TABLE unavailable_secret RENAME TO secret"); err != nil {
				t.Error(err)
			}
		})
		err = VerifyKey(ctx, pool, cipher)
		if err == nil || !strings.Contains(err.Error(), "read existing secret for key verification") {
			t.Fatalf("existing secret read failure = %v", err)
		}
		var count int
		if err := pool.QueryRow(ctx, "SELECT count(*) FROM key_verification_canary").Scan(&count); err != nil || count != 0 {
			t.Fatalf("canary count after read failure = %d, %v; want 0", count, err)
		}
	})

	t.Run("single-value schema and key recovery", func(t *testing.T) {
		org := "10000000-0000-0000-0000-000000000001"
		id := "20000000-0000-0000-0000-000000000001"
		identity := encryption.SecretContext{OrganizationID: org, SecretID: id, Version: 1, Hosts: []string{"host"}, Headers: map[string]string{"Authorization": "Bearer {value}"}}
		envelope, err := cipher.Encrypt(ctx, identity, []byte("test secret"))
		if err != nil {
			t.Fatal(err)
		}
		otherVersion := identity
		otherVersion.Version = 2
		if _, err := cipher.Decrypt(ctx, otherVersion, envelope); err == nil {
			t.Fatal("ciphertext accepted a different AAD version")
		}
		normalized, err := NormalizeName("open-ai")
		if err != nil {
			t.Fatal(err)
		}
		insert := `INSERT INTO secret(id,organization_id,scope,name,name_normalized,ciphertext,encrypted_dek,key_id,hosts,headers,placeholder,created_by) VALUES ($1,$2,'org','open-ai',$3,$4,$5,$6,ARRAY['host'],'{"Authorization":"Bearer {value}"}','p','test')`
		if _, err := pool.Exec(ctx, insert, id, org, normalized, envelope.Ciphertext, envelope.WrappedDEK.Ciphertext, envelope.WrappedDEK.KeyID); err != nil {
			t.Fatal(err)
		}
		for _, tc := range []struct{ hosts, headers, placeholder, constraint string }{
			{"{}", `{"A":"b"}`, "p", "secret_hosts_check"},
			{"{host}", `{}`, "p", "secret_headers_check"},
			{"{host}", `[]`, "p", "secret_headers_check"},
			{"{host}", `{"A":"b"}`, "", "secret_placeholder_check"},
		} {
			_, err := pool.Exec(ctx, `INSERT INTO secret(organization_id,scope,name,name_normalized,ciphertext,encrypted_dek,key_id,hosts,headers,placeholder,created_by) VALUES ($1,'org','invalid','INVALID','x','y','env:key',$2::text[],$3::jsonb,$4,'test')`, org, tc.hosts, tc.headers, tc.placeholder)
			var pgErr *pgconn.PgError
			if !errors.As(err, &pgErr) || pgErr.Code != "23514" || pgErr.ConstraintName != tc.constraint {
				t.Errorf("invalid secret: got %v; want check %s", err, tc.constraint)
			}
		}
		if _, err := pool.Exec(ctx, `UPDATE secret SET ciphertext='other' WHERE id=$1`, id); err == nil {
			t.Error("mutable ciphertext accepted")
		}
		if _, err := pool.Exec(ctx, "DELETE FROM key_verification_canary"); err != nil {
			t.Fatal(err)
		}
		if err := VerifyKey(ctx, pool, testCipher(t, 2)); err == nil {
			t.Error("wrong key recreated canary despite existing secret")
		}
		if err := VerifyKey(ctx, pool, cipher); err != nil {
			t.Fatal(err)
		}
		if _, err := pool.Exec(ctx, `UPDATE secret SET hosts=ARRAY['other'] WHERE id=$1`, id); err == nil {
			t.Error("mutable hosts accepted")
		}
		if _, err := pool.Exec(ctx, `UPDATE secret SET encrypted_dek='new', key_id='env:new' WHERE id=$1`, id); err != nil {
			t.Error(err)
		}
		for _, tc := range []struct {
			name, statement, code, constraint string
			args                              []any
		}{
			{"duplicate normalized name", `INSERT INTO secret(organization_id,scope,name,name_normalized,ciphertext,encrypted_dek,key_id,hosts,headers,placeholder,created_by) VALUES ($1,'org','open_ai',$2,'x','y','env:key',ARRAY['host'],'{"A":"b"}','p','test')`, "23505", "secret_org_name_uq", []any{org, normalized}},
			{"incorrect normalization", `INSERT INTO secret(organization_id,scope,name,name_normalized,ciphertext,encrypted_dek,key_id,hosts,headers,placeholder,created_by) VALUES ($1,'org','abc','OTHER','x','y','env:key',ARRAY['host'],'{"A":"b"}','p','test')`, "23514", "secret_check1", []any{org}},
		} {
			_, err := pool.Exec(ctx, tc.statement, tc.args...)
			var pgErr *pgconn.PgError
			if !errors.As(err, &pgErr) || pgErr.Code != tc.code || pgErr.ConstraintName != tc.constraint {
				t.Errorf("%s: got %v, want SQLSTATE %s constraint %s", tc.name, err, tc.code, tc.constraint)
			}
		}
		if _, err := pool.Exec(ctx, `DELETE FROM secret WHERE id=$1`, id); err != nil {
			t.Fatal(err)
		}
		replacementID := "20000000-0000-0000-0000-000000000004"
		replacementIdentity := identity
		replacementIdentity.SecretID = replacementID
		replacement, err := cipher.Encrypt(ctx, replacementIdentity, []byte("replacement secret"))
		if err != nil {
			t.Fatal(err)
		}
		if _, err := pool.Exec(ctx, insert, replacementID, org, normalized, replacement.Ciphertext, replacement.WrappedDEK.Ciphertext, replacement.WrappedDEK.KeyID); err != nil {
			t.Fatalf("recreate secret with a new ID: %v", err)
		}
		if _, err := pool.Exec(ctx, `DELETE FROM secret WHERE id=$1`, replacementID); err != nil {
			t.Fatal(err)
		}
		for i, box := range []string{"box-a", "box-b"} {
			boxID := fmt.Sprintf("20000000-0000-0000-0000-%012d", i+2)
			boxName, err := NormalizeName("café")
			if err != nil {
				t.Fatal(err)
			}
			_, err = pool.Exec(ctx, `INSERT INTO secret(id,organization_id,scope,box_id,name,name_normalized,ciphertext,encrypted_dek,key_id,hosts,headers,placeholder,created_by) VALUES ($1,$2,'box',$3,'café',$4,'x','y','env:key',ARRAY['host'],'{"A":"b"}','p','test')`, boxID, org, box, boxName)
			if err != nil {
				t.Fatal(err)
			}
		}
	})
}

type unavailableProvider struct{}

func (unavailableProvider) Wrap(context.Context, []byte, []byte) (encryption.WrappedDEK, error) {
	return encryption.WrappedDEK{}, encryption.ErrProviderUnavailable
}

func (unavailableProvider) Unwrap(context.Context, encryption.WrappedDEK, []byte) ([]byte, error) {
	return nil, encryption.ErrProviderUnavailable
}

func testCipher(t *testing.T, key byte) *encryption.Cipher {
	t.Helper()
	provider, err := encryption.NewEnvKeyProvider("env:test", base64.StdEncoding.EncodeToString(bytesOf(key, 32)))
	if err != nil {
		t.Fatal(err)
	}
	cipher, err := encryption.NewCipher(provider)
	if err != nil {
		t.Fatal(err)
	}
	return cipher
}

func bytesOf(value byte, n int) []byte { return []byte(strings.Repeat(string([]byte{value}), n)) }

func TestMigrationProcess(t *testing.T) {
	dsn := os.Getenv("SECRET_MIGRATION_PROCESS_URL")
	if dsn == "" {
		t.Skip("integration subprocess only")
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
	defer cancel()
	pool, err := pgxpool.New(ctx, dsn)
	if err != nil {
		t.Fatal(err)
	}
	defer pool.Close()
	if err := Initialize(ctx, pool, testCipher(t, 1)); err != nil {
		t.Fatal(err)
	}
}
