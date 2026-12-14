-- A projection, never a second queue. Only the latest revision can own work.
create view ref_work as
with current as (
  select r.task_id, r.revision, r.assignee, t.group_path,
         json_extract(r.manifest,'$.reviewer') as reviewer,
         coalesce(s.id, json_extract(r.manifest,'$.reviewer')) as publisher,
         case when r.verdict='pass' then 'approved'
              when r.verdict='redo' then 'redo'
              when r.revoked_at is not null then 'revoked'
              when r.submitted_at is not null then 'submitted'
              when w.id is null then 'orphaned'
              when r.accepted_at is not null then 'accepted'
              else 'assigned' end as phase
    from task_refs r join tasks t on t.n=r.task_id
    left join sessions s on s.id=json_extract(r.manifest,'$.source')
      and s.created_at=json_extract(r.manifest,'$.source_created')
      and s.group_path=t.group_path and s.archived_at=0
    left join sessions w on w.id=r.assignee and w.created_at=json_extract(r.manifest,'$.assignee_created')
      and w.group_path=t.group_path and w.archived_at=0
   where r.revision=(select max(revision) from task_refs where task_id=r.task_id)
)
select current.*,
       case phase when 'approved' then null
                  when 'assigned' then assignee when 'accepted' then assignee
                  when 'submitted' then reviewer else publisher end as owner,
       case phase when 'approved' then null
                  when 'assigned' then 'accept' when 'accepted' then 'submit'
                  when 'submitted' then 'review'
                  else case when publisher<>(select router from groups where path=group_path)
                            then 'restore_router' when phase='orphaned' then 'revoke' else 'publish' end
       end as next_action
from current;

-- Protect the next reviewer in advance. A released source can be succeeded by
-- the pinned reviewer, but only after explicit appointment as group router.
create view ref_required as
select reviewer as id from ref_work where phase in ('assigned','accepted','submitted')
union all select owner from ref_work where owner is not null;

create trigger ref_keep_session before delete on sessions
when exists(select 1 from ref_required where id=old.id)
begin select raise(abort,'session required by active task reference'); end;
create trigger ref_keep_scope before update of archived_at,group_path,dir on sessions
when (new.archived_at<>0 or new.group_path<>old.group_path or new.dir<>old.dir)
 and exists(select 1 from ref_required where id=old.id)
begin select raise(abort,'session required by active task reference'); end;
create trigger ref_keep_project before update of path,default_path on groups
when (new.path<>old.path or new.default_path<>old.default_path)
 and exists(select 1 from ref_work where group_path=old.path and owner is not null)
begin select raise(abort,'project required by active task reference'); end;
create trigger ref_keep_group before delete on groups
when exists(select 1 from ref_work where group_path=old.path and owner is not null)
begin select raise(abort,'project required by active task reference'); end;

-- Older prototypes finished the task on submission. Preserve the result in
-- task_refs while reopening exactly those current tickets still awaiting work.
update tasks set done_at=0, result='', session=(select owner from ref_work where task_id=n)
where n in (select task_id from ref_work where phase in ('submitted','redo','orphaned'));
