package secretstore

import (
	"context"
	"errors"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
)

var ErrOrganizationNameConflict = errors.New("organization secret name already exists")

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

type BoxOwner struct {
	Organization string `json:"organization_id"`
	Box          string `json:"box_id"`
}

func ListBoxOwners(ctx context.Context, db *pgxpool.Pool, after BoxOwner) ([]BoxOwner, error) {
	rows, err := db.Query(ctx, `SELECT DISTINCT organization_id, box_id FROM secret
		WHERE scope='box' AND (organization_id,box_id) > ($1::uuid,$2)
		ORDER BY organization_id,box_id LIMIT 100`, after.Organization, after.Box)
	if err != nil {
		return nil, err
	}
	return pgx.CollectRows(rows, pgx.RowToStructByPos[BoxOwner])
}
