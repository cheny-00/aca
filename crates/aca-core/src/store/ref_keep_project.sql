create trigger ref_keep_project before update of path,default_path on groups
when (new.path<>old.path or new.default_path<>old.default_path)
 and exists(select 1 from ref_projects where path=old.path)
begin select raise(abort,'group path and directory pinned by task reference history'); end;
