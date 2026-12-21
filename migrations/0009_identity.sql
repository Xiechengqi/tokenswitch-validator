ALTER TABLE machines ADD COLUMN identity TEXT NOT NULL DEFAULT '';
UPDATE machines SET identity=lower(hex(randomblob(16)));
CREATE UNIQUE INDEX machine_identity ON machines(identity);
CREATE TRIGGER machine_insert_identity AFTER INSERT ON machines BEGIN
 UPDATE machines SET identity=lower(hex(randomblob(16))) WHERE id=new.id;
END;
DROP TRIGGER machine_connection_changed;
CREATE TRIGGER machine_connection_changed AFTER UPDATE OF ip,ssh_port,ssh_user ON machines
WHEN (old.ip,old.ssh_port,old.ssh_user) IS NOT (new.ip,new.ssh_port,new.ssh_user) BEGIN
 UPDATE machines SET identity=lower(hex(randomblob(16))) WHERE id=new.id;
 UPDATE agents SET execution_revision=execution_revision+1,enabled=0 WHERE id IN (SELECT agent_id FROM agent_machines WHERE machine_id=new.id);
 UPDATE environments SET revision=revision+1;
END;
CREATE TRIGGER bind_agent AFTER INSERT ON agent_machines BEGIN
 UPDATE agents SET execution_revision=execution_revision+1 WHERE id=new.agent_id;
END;
CREATE TRIGGER unbind_agent AFTER DELETE ON agent_machines BEGIN
 UPDATE agents SET execution_revision=execution_revision+1,enabled=0,binary_path='',last_version='',last_binary_sha256='' WHERE id=old.agent_id;
END;
CREATE TRIGGER rebind_agent AFTER UPDATE ON agent_machines
WHEN (old.agent_id,old.machine_id) IS NOT (new.agent_id,new.machine_id) BEGIN
 UPDATE agents SET execution_revision=execution_revision+1 WHERE id IN (old.agent_id,new.agent_id);
END;
-- Legacy remote contexts have only a row number. Keep them as history.
DROP VIEW execution_contexts;
CREATE VIEW execution_contexts AS
 SELECT t.environment_id,t.provider_id,a.id agent_id,
 t.execution_revision||':'||a.execution_revision||':'||coalesce(m.identity,'0')||':'||p.provider_type AS context
 FROM targets t JOIN providers p ON p.id=t.provider_id CROSS JOIN agents a
 LEFT JOIN agent_machines b ON b.agent_id=a.id LEFT JOIN machines m ON m.id=b.machine_id;
ALTER TABLE cell_results ADD COLUMN tested_host TEXT NOT NULL DEFAULT '';
CREATE TRIGGER capture_host AFTER INSERT ON cell_results BEGIN
 UPDATE cell_results SET tested_host=coalesce((SELECT m.ssh_user||'@'||m.ip||':'||m.ssh_port FROM agent_machines b JOIN machines m ON m.id=b.machine_id WHERE b.agent_id=new.agent_id),'本机') WHERE id=new.id;
END;
DROP VIEW recent_conclusions;
CREATE INDEX idx_comparable ON cell_results(environment_id,cli_mode,agent_id,provider_id,execution_context,scenario_set,judgement_version,model,agent_version,binary_sha256,id DESC)
 WHERE status IN ('pass','partial','fail');
CREATE VIEW latest_display AS SELECT c.* FROM execution_contexts x CROSS JOIN cell_results c
 WHERE c.id = (SELECT r.id FROM cell_results r
 WHERE r.environment_id=x.environment_id AND r.agent_id=x.agent_id AND r.provider_id=x.provider_id
 AND r.cli_mode='default' AND r.execution_context=x.context AND r.status NOT IN ('running','queued','cancelled')
 ORDER BY r.id DESC LIMIT 1);
CREATE VIEW recent_conclusions AS
 SELECT * FROM latest_display
 UNION ALL
 SELECT c.* FROM latest_display x CROSS JOIN cell_results c
 WHERE x.status IN ('pass','partial','fail') AND c.id=(
 SELECT r.id FROM cell_results r WHERE r.environment_id=x.environment_id AND r.cli_mode=x.cli_mode
 AND r.agent_id=x.agent_id AND r.provider_id=x.provider_id AND r.execution_context=x.execution_context
 AND r.scenario_set=x.scenario_set AND r.judgement_version=x.judgement_version AND r.model=x.model
 AND r.agent_version=x.agent_version AND r.binary_sha256=x.binary_sha256
 AND r.status IN ('pass','partial','fail') AND r.id<x.id ORDER BY r.id DESC LIMIT 1);
UPDATE environments SET revision=revision+1;
CREATE TRIGGER session_delete AFTER DELETE ON environments  BEGIN
 DELETE FROM settings WHERE key IN ('router_device_secret.'||old.id,'router_device_id.'||old.id,'router_refresh_token.'||old.id,'router_last_sync_at.'||old.id,'router_last_sync_status.'||old.id,'router_last_sync_detail.'||old.id);
END;
CREATE TRIGGER session_insert AFTER INSERT ON environments  BEGIN
 DELETE FROM settings WHERE key IN ('router_device_secret.'||new.id,'router_device_id.'||new.id,'router_refresh_token.'||new.id,'router_last_sync_at.'||new.id,'router_last_sync_status.'||new.id,'router_last_sync_detail.'||new.id);
END;
CREATE TRIGGER session_change AFTER UPDATE OF router_url,admin_email ON environments WHEN rtrim(old.router_url,'/')!=rtrim(new.router_url,'/') OR lower(old.admin_email)!=lower(new.admin_email) BEGIN
 DELETE FROM settings WHERE key IN ('router_device_secret.'||old.id,'router_device_id.'||old.id,'router_refresh_token.'||old.id,'router_last_sync_at.'||old.id,'router_last_sync_status.'||old.id,'router_last_sync_detail.'||old.id);
END;

CREATE TABLE share_cooldowns(
 environment_id INTEGER NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
 share_id TEXT NOT NULL,
 until_ms INTEGER NOT NULL,
 PRIMARY KEY(environment_id,share_id)
);
