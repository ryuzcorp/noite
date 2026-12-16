CREATE TABLE `console_invitation` (
	`id` text PRIMARY KEY NOT NULL,
	`email` text NOT NULL,
	`role` text DEFAULT 'member' NOT NULL,
	`token_hash` text NOT NULL,
	`invited_by_user_id` text NOT NULL,
	`created_at` integer NOT NULL,
	`expires_at` integer NOT NULL,
	`accepted_at` integer
);
--> statement-breakpoint
CREATE INDEX `console_invitation_email_idx` ON `console_invitation` (`email`);--> statement-breakpoint
CREATE INDEX `console_invitation_token_hash_idx` ON `console_invitation` (`token_hash`);--> statement-breakpoint
CREATE INDEX `console_invitation_expires_idx` ON `console_invitation` (`expires_at`);--> statement-breakpoint
ALTER TABLE `user` ADD `role` text DEFAULT 'member' NOT NULL;