-- void:allow-destructive
CREATE TABLE `console_session` (
	`id` text PRIMARY KEY NOT NULL,
	`token_hash` text NOT NULL,
	`user_id` text NOT NULL,
	`created_at` integer NOT NULL,
	`fresh_auth_at` integer NOT NULL,
	`fresh_auth_instance_id` text,
	`last_seen_at` integer NOT NULL,
	`expires_at` integer NOT NULL,
	FOREIGN KEY (`user_id`) REFERENCES `console_user`(`id`) ON UPDATE no action ON DELETE cascade
);
--> statement-breakpoint
CREATE UNIQUE INDEX `console_session_token_hash_unique` ON `console_session` (`token_hash`);--> statement-breakpoint
CREATE INDEX `console_session_user_idx` ON `console_session` (`user_id`);--> statement-breakpoint
CREATE INDEX `console_session_expires_idx` ON `console_session` (`expires_at`);--> statement-breakpoint
CREATE TABLE `console_user` (
	`id` text PRIMARY KEY NOT NULL,
	`display_name` text NOT NULL,
	`email` text,
	`created_at` integer NOT NULL,
	`last_seen_at` integer NOT NULL
);
--> statement-breakpoint
DROP TABLE `console_invitation`;--> statement-breakpoint
DROP TABLE `console_meta`;--> statement-breakpoint
DROP TABLE `account`;--> statement-breakpoint
DROP TABLE `passkey`;--> statement-breakpoint
DROP TABLE `session`;--> statement-breakpoint
DROP TABLE `user`;--> statement-breakpoint
DROP TABLE `verification`;--> statement-breakpoint
PRAGMA foreign_keys=OFF;--> statement-breakpoint
CREATE TABLE `__new_oauth_pending` (
	`state` text PRIMARY KEY NOT NULL,
	`owner_user_id` text,
	`mode` text DEFAULT 'connect' NOT NULL,
	`return_to` text,
	`instance_id` text,
	`api_origin` text NOT NULL,
	`issuer` text NOT NULL,
	`authorization_endpoint` text NOT NULL,
	`token_endpoint` text NOT NULL,
	`revocation_endpoint` text NOT NULL,
	`display_name` text NOT NULL,
	`kind` text DEFAULT 'connected' NOT NULL,
	`nonce` text NOT NULL,
	`code_verifier` text NOT NULL,
	`redirect_uri` text NOT NULL,
	`client_id` text NOT NULL,
	`scope` text NOT NULL,
	`created_at` integer NOT NULL,
	`expires_at` integer NOT NULL,
	FOREIGN KEY (`owner_user_id`) REFERENCES `console_user`(`id`) ON UPDATE no action ON DELETE cascade
);
--> statement-breakpoint
DROP TABLE `oauth_pending`;--> statement-breakpoint
ALTER TABLE `__new_oauth_pending` RENAME TO `oauth_pending`;--> statement-breakpoint
PRAGMA foreign_keys=ON;--> statement-breakpoint
CREATE INDEX `oauth_pending_expires_idx` ON `oauth_pending` (`expires_at`);--> statement-breakpoint
CREATE TABLE `__new_instance` (
	`id` text PRIMARY KEY NOT NULL,
	`owner_user_id` text NOT NULL,
	`principal_id` text NOT NULL,
	`signin_enabled` integer DEFAULT 0 NOT NULL,
	`kind` text DEFAULT 'connected' NOT NULL,
	`display_name` text NOT NULL,
	`api_origin` text NOT NULL,
	`issuer` text NOT NULL,
	`authorization_endpoint` text NOT NULL,
	`token_endpoint` text NOT NULL,
	`revocation_endpoint` text NOT NULL,
	`client_id` text NOT NULL,
	`scope` text DEFAULT '' NOT NULL,
	`status` text DEFAULT 'ok' NOT NULL,
	`status_message` text,
	`access_token_enc` text,
	`access_expires_at` integer,
	`refresh_token_enc` text,
	`refresh_lease_until` integer,
	`refresh_lease_owner` text,
	`created_at` integer NOT NULL,
	`updated_at` integer NOT NULL,
	`last_used_at` integer,
	FOREIGN KEY (`owner_user_id`) REFERENCES `console_user`(`id`) ON UPDATE no action ON DELETE cascade
);
--> statement-breakpoint
DROP TABLE `instance`;--> statement-breakpoint
ALTER TABLE `__new_instance` RENAME TO `instance`;--> statement-breakpoint
CREATE INDEX `instance_owner_idx` ON `instance` (`owner_user_id`);--> statement-breakpoint
CREATE INDEX `instance_last_used_idx` ON `instance` (`last_used_at`);--> statement-breakpoint
CREATE UNIQUE INDEX `instance_origin_principal_idx` ON `instance` (`api_origin`,`principal_id`);