-- Upgrade the active-only guards from dc13671d without altering any manifest.
-- Match the pinned path as well as the ticket: a previously renamed project
-- can still be moved back, and a namesake cannot acquire its history.
create view ref_projects as
select t.group_path as path from tasks t
where exists (select 1 from task_refs r where r.task_id=t.n
              and json_extract(r.manifest, '$.project')=t.group_path);

drop trigger if exists ref_keep_project;
drop trigger if exists ref_keep_group;
create trigger ref_keep_project before update of path,default_path on groups
when (new.path<>old.path or new.default_path<>old.default_path)
 and exists(select 1 from ref_projects where path=old.path)
begin select raise(abort,'group path and directory pinned by task reference history'); end;
create trigger ref_keep_group before delete on groups
when exists(select 1 from ref_projects where path=old.path)
begin select raise(abort,'group pinned by task reference history'); end;
