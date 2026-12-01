package secretstore

import (
	"context"
	"errors"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
)

var ErrOrganizationNameConflict = errors.New("organization secret name already exists")

type OrganizationSecretIdentity struct {
	ID   string `json:"id"`
	Name string `json:"name"`
}

func ListOrganizationSecrets(ctx context.Context, db *pgxpool.Pool, org, after string, limit int) ([]OrganizationSecretIdentity, error) {
	rows, err := db.Query(ctx, `SELECT id::text, name FROM secret
		WHERE organization_id=$1 AND scope='org' AND (NULLIF($2::text,'') IS NULL OR id>NULLIF($2::text,'')::uuid)
		ORDER BY id LIMIT $3`, org, after, limit)
	if err != nil {
		return nil, err
	}
	return pgx.CollectRows(rows, pgx.RowToStructByPos[OrganizationSecretIdentity])
}

func CheckOrganizationSecret(ctx context.Context, db *pgxpool.Pool, org, id string) error {
	var exists bool
	return db.QueryRow(ctx, "SELECT true FROM secret WHERE organization_id=$1 AND id=$2 AND scope='org'", org, id).Scan(&exists)
}

func DeleteOrganizationSecret(ctx context.Context, db *pgxpool.Pool, org, id string) error {
	_, err := db.Exec(ctx, "DELETE FROM secret WHERE organization_id=$1 AND id=$2 AND scope='org'", org, id)
	return err
}

func InsertOrganizationSecret(ctx context.Context, db *pgxpool.Pool, org string, s Secret) error {
	m := s.Metadata
	tag, err := db.Exec(ctx, `INSERT INTO secret
		(id,organization_id,scope,name,name_normalized,ciphertext,encrypted_dek,key_id,hosts,headers,placeholder,created_by)
		VALUES ($1,$2,'org',$3,$4,$5,$6,$7,$8,$9,$10,$11)
		ON CONFLICT (organization_id,name_normalized) WHERE scope='org' DO NOTHING`,
		m.ID, org, m.Name, m.NormalizedName, s.Envelope.Ciphertext, s.Envelope.WrappedDEK.Ciphertext, s.Envelope.WrappedDEK.KeyID, m.Hosts, m.Headers, m.Placeholder, m.CreatedBy)
	if err == nil && tag.RowsAffected() == 0 {
		return ErrOrganizationNameConflict
	}
	return err
}

type Reference struct {
	ID          string            `json:"id"`
	Name        string            `json:"name"`
	Hosts       []string          `json:"hosts"`
	Headers     map[string]string `json:"headers"`
	Placeholder string            `json:"placeholder"`
}

func ResolveOrganizationSecrets(ctx context.Context, db *pgxpool.Pool, org string, names []string) ([]Reference, error) {
	rows, err := db.Query(ctx, `SELECT s.id::text,s.name,s.hosts,s.headers,s.placeholder
		FROM unnest($2::text[]) WITH ORDINALITY AS requested(name,position)
		JOIN secret s ON s.organization_id=$1 AND s.scope='org' AND s.disabled_at IS NULL
		  AND s.name_normalized=requested.name
		ORDER BY requested.position`, org, names)
	if err != nil {
		return nil, err
	}
	refs, err := pgx.CollectRows(rows, pgx.RowToStructByPos[Reference])
	if err == nil && len(refs) != len(names) {
		return nil, pgx.ErrNoRows
	}
	return refs, err
}
