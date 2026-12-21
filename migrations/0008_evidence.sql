-- Existing rows cannot be attributed to a specific configuration revision.
ALTER TABLE agents ADD COLUMN operator_disabled INTEGER NOT NULL DEFAULT 0;
UPDATE agents SET operator_disabled=1 WHERE enabled=0 AND id IN (SELECT agent_id FROM agent_machines);
ALTER TABLE agents ADD COLUMN execution_revision INTEGER NOT NULL DEFAULT 1;
ALTER TABLE targets ADD COLUMN execution_revision TEXT NOT NULL DEFAULT '';
UPDATE targets SET execution_revision=lower(hex(randomblob(16)));
ALTER TABLE cell_results ADD COLUMN execution_context TEXT NOT NULL DEFAULT '';
ALTER TABLE cell_results ADD COLUMN tested_family TEXT NOT NULL DEFAULT '';
ALTER TABLE cell_results ADD COLUMN tested_agent_key TEXT NOT NULL DEFAULT '';
ALTER TABLE cell_results ADD COLUMN tested_machine INTEGER;
ALTER TABLE cell_results ADD COLUMN scenario_set TEXT NOT NULL DEFAULT '';
CREATE TRIGGER target_insert_revision AFTER INSERT ON targets BEGIN
 UPDATE targets SET execution_revision=lower(hex(randomblob(16))) WHERE id=new.id;
END;
CREATE TRIGGER target_revision AFTER UPDATE OF base_url,api_key,share_id,protocols,model_messages,model_chat,model_responses,model_generate_content ON targets
WHEN (old.base_url,old.api_key,old.share_id,old.protocols,old.model_messages,old.model_chat,old.model_responses,old.model_generate_content)
 IS NOT (new.base_url,new.api_key,new.share_id,new.protocols,new.model_messages,new.model_chat,new.model_responses,new.model_generate_content)
BEGIN
 UPDATE targets SET execution_revision=lower(hex(randomblob(16))) WHERE id=new.id;
END;
CREATE TRIGGER environment_revision AFTER UPDATE OF router_url,admin_email,default_base_url,default_api_key ON environments
WHEN (old.router_url,old.admin_email,old.default_base_url,old.default_api_key) IS NOT (new.router_url,new.admin_email,new.default_base_url,new.default_api_key)
BEGIN
 UPDATE targets SET execution_revision=lower(hex(randomblob(16))) WHERE environment_id=new.id;
END;
CREATE TRIGGER agent_revision AFTER UPDATE ON agents
WHEN (old.protocol,old.binary_path,old.args_template,old.continue_template,old.files_template,old.env_template,old.client_family,old.router_agent_key,old.output_format,old.use_tap)
 IS NOT (new.protocol,new.binary_path,new.args_template,new.continue_template,new.files_template,new.env_template,new.client_family,new.router_agent_key,new.output_format,new.use_tap)
BEGIN
 UPDATE agents SET execution_revision=execution_revision+1 WHERE id=new.id;
END;
CREATE VIEW execution_contexts AS
 SELECT t.environment_id,t.provider_id,a.id agent_id,
 t.execution_revision||':'||a.execution_revision||':'||coalesce(m.machine_id,0)||':'||p.provider_type AS context
 FROM targets t JOIN providers p ON p.id=t.provider_id CROSS JOIN agents a
 LEFT JOIN agent_machines m ON m.agent_id=a.id;
CREATE TRIGGER capture_context AFTER INSERT ON cell_results BEGIN
 UPDATE cell_results SET
 execution_context=coalesce((SELECT context FROM execution_contexts WHERE environment_id=new.environment_id AND provider_id=new.provider_id AND agent_id=new.agent_id),'unbound'),
 tested_family=(SELECT client_family FROM agents WHERE id=new.agent_id),
 tested_agent_key=(SELECT router_agent_key FROM agents WHERE id=new.agent_id),
 tested_machine=(SELECT machine_id FROM agent_machines WHERE agent_id=new.agent_id),
 scenario_set=(SELECT scenarios FROM runs WHERE id=new.run_id)
 WHERE id=new.id;
END;
CREATE INDEX idx_result_context ON cell_results(environment_id,cli_mode,agent_id,provider_id,execution_context,id DESC);
CREATE INDEX idx_scenario_cell ON scenario_results(cell_result_id,id);
CREATE VIEW current_results AS
 SELECT c.* FROM cell_results c JOIN execution_contexts x
 ON c.environment_id=x.environment_id AND c.provider_id=x.provider_id AND c.agent_id=x.agent_id AND c.execution_context=x.context;
UPDATE environments SET revision=revision+1;

CREATE VIEW recent_conclusions AS
 SELECT c.* FROM execution_contexts x CROSS JOIN cell_results c
 WHERE c.id = (SELECT r.id FROM cell_results r
 WHERE r.environment_id=x.environment_id AND r.agent_id=x.agent_id AND r.provider_id=x.provider_id
 AND r.cli_mode='default' AND r.execution_context=x.context AND r.status NOT IN ('running','queued','cancelled')
 ORDER BY r.id DESC LIMIT 1)
 UNION ALL
 SELECT c.* FROM execution_contexts x CROSS JOIN cell_results c
 WHERE c.id = (SELECT r.id FROM cell_results r
 WHERE r.environment_id=x.environment_id AND r.agent_id=x.agent_id AND r.provider_id=x.provider_id
 AND r.cli_mode='default' AND r.execution_context=x.context AND r.status NOT IN ('running','queued','cancelled')
 ORDER BY r.id DESC LIMIT 1 OFFSET 1);
CREATE TRIGGER machine_connection_changed AFTER UPDATE OF ssh_port,ssh_user ON machines
WHEN old.ssh_port!=new.ssh_port OR old.ssh_user!=new.ssh_user BEGIN
 UPDATE agents SET execution_revision=execution_revision+1, enabled=0 WHERE id IN (SELECT agent_id FROM agent_machines WHERE machine_id=new.id);
 UPDATE environments SET revision=revision+1;
END;
CREATE INDEX idx_budget ON scenario_results(created_at,scenario,attempts);

-- One debit per attempt, independent of mutable result rows and deletion.
CREATE TABLE invocation_debits(at INTEGER NOT NULL,units INTEGER NOT NULL);
CREATE INDEX idx_debits_at ON invocation_debits(at,units);
INSERT INTO invocation_debits SELECT created_at, attempts * CASE WHEN scenario='multi_turn' THEN 2 ELSE 1 END FROM scenario_results WHERE attempts>0;
CREATE TRIGGER debit_first AFTER INSERT ON scenario_results WHEN new.attempts>0 BEGIN
 INSERT INTO invocation_debits VALUES(new.created_at,new.attempts * CASE WHEN new.scenario='multi_turn' THEN 2 ELSE 1 END);
END;
CREATE TRIGGER debit_retry AFTER UPDATE OF attempts ON scenario_results WHEN new.attempts>old.attempts BEGIN
 INSERT INTO invocation_debits VALUES(CAST(unixepoch('subsec')*1000 AS INTEGER),(new.attempts-old.attempts) * CASE WHEN new.scenario='multi_turn' THEN 2 ELSE 1 END);
END;
