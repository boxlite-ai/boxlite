-- +goose Up
CREATE TABLE retired_box_secret_owner (
    organization_id uuid NOT NULL,
    box_id varchar(64) NOT NULL,
    PRIMARY KEY (organization_id, box_id)
);
