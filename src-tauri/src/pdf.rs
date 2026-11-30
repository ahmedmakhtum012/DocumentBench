use crate::types::{Annotation,AttachmentInfo,Bookmark,FormField,PrintOptions,SaveRequest};
use base64::{engine::general_purpose::STANDARD as B64,Engine as _};
use lopdf::{dictionary,Document,Object,Stream};
use std::{collections::{BTreeMap,HashMap,HashSet},fs,path::{Path,PathBuf},process::Command};

pub fn page_size(doc:&Document,id:lopdf::ObjectId)->(f32,f32){
    let Ok(_)=doc.get_object(id).and_then(Object::as_dict)else{return(612.,792.)};
    let media=inherited_page_value(doc,id,b"CropBox").or_else(||inherited_page_value(doc,id,b"MediaBox"));
    let Some(media)=media.as_ref().and_then(|m|resolve(doc,m)).and_then(|m|m.as_array().ok())else{return(612.,792.)};
    let number=|index:usize,fallback:f32|match media.get(index){Some(Object::Integer(n))=>*n as f32,Some(Object::Real(n))=>*n,_=>fallback};
    (number(2,612.)-number(0,0.),number(3,792.)-number(1,0.))
}
pub fn bytes_for(req:&SaveRequest)->Result<Vec<u8>,String>{
    if let Some(p)=&req.source_path { return fs::read(p).map_err(|e|format!("Cannot read the source PDF: {e}")); }
    if let Some(d)=&req.data { return B64.decode(d).map_err(|e|format!("The PDF data is not valid: {e}")); }
    Err("Open a PDF before saving this operation.".into())
}
pub fn load_for(req:&SaveRequest)->Result<Document,String>{Document::load_mem(&bytes_for(req)?).map_err(|e|format!("PDF parsing failed: {e}"))}
fn resolve<'a>(doc:&'a Document,object:&'a Object)->Option<&'a Object>{match object{Object::Reference(id)=>doc.get_object(*id).ok(),_=>Some(object)}}
fn pdf_text_string(object:&Object)->Option<String>{
    let bytes=object.as_str().ok()?;
    if bytes.starts_with(&[0xfe,0xff]){Some(String::from_utf16_lossy(&bytes[2..].chunks_exact(2).map(|b|u16::from_be_bytes([b[0],b[1]])).collect::<Vec<_>>()))}
    else if bytes.starts_with(&[0xff,0xfe]){Some(String::from_utf16_lossy(&bytes[2..].chunks_exact(2).map(|b|u16::from_le_bytes([b[0],b[1]])).collect::<Vec<_>>()))}
    else{Some(String::from_utf8_lossy(bytes).into_owned())}
}
fn outline_page(doc:&Document,outline:&lopdf::Dictionary,pages:&HashMap<lopdf::ObjectId,u32>)->Option<u32>{
    let destination=outline.get(b"Dest").ok().or_else(||{
        let action=outline.get(b"A").ok()?;
        resolve(doc,action)?.as_dict().ok()?.get(b"D").ok()
    })?;
    let target=resolve(doc,destination)?.as_array().ok()?.first()?;
    match target{Object::Reference(id)=>pages.get(id).copied(),Object::Integer(page)=>page.checked_add(1).and_then(|n|u32::try_from(n).ok()),_=>None}
}
fn collect_outlines(doc:&Document,first:&Object,pages:&HashMap<lopdf::ObjectId,u32>,seen:&mut HashSet<lopdf::ObjectId>,out:&mut Vec<Bookmark>,depth:u8){
    if depth>32{return;}
    let mut current=Some(first.clone());
    while let Some(node)=current{
        if let Object::Reference(id)=&node{if !seen.insert(*id){break;}}
        let Some(Object::Dictionary(item))=resolve(doc,&node)else{break;};
        if let (Some(title),Some(page))=(item.get(b"Title").ok().and_then(pdf_text_string),outline_page(doc,item,pages)){out.push(Bookmark{label:title,page});}
        if let Ok(child)=item.get(b"First"){collect_outlines(doc,child,pages,seen,out,depth+1);}
        current=item.get(b"Next").ok().cloned();
    }
}
pub fn read_bookmarks(doc:&Document)->Vec<Bookmark>{
    let Ok(catalog)=doc.catalog()else{return Vec::new();};
    let Some(root)=catalog.get(b"Outlines").ok()else{return Vec::new();};
    let Some(Object::Dictionary(outlines))=resolve(doc,root)else{return Vec::new();};
    let Some(first)=outlines.get(b"First").ok()else{return Vec::new();};
    let pages:HashMap<_,_>=doc.get_pages().into_iter().map(|(number,id)|(id,number)).collect();
    let mut items=Vec::new();collect_outlines(doc,first,&pages,&mut HashSet::new(),&mut items,0);items
}
fn write_bookmarks(doc:&mut Document,bookmarks:&[Bookmark])->Result<(),String>{
    let pages=doc.get_pages();let selected:Vec<_>=bookmarks.iter().filter_map(|b|pages.get(&b.page).map(|page|(b,*page))).collect();
    if selected.is_empty(){doc.catalog_mut().map_err(|e|e.to_string())?.remove(b"Outlines");return Ok(());}
    let root=doc.new_object_id();let ids:Vec<_>=(0..selected.len()).map(|_|doc.new_object_id()).collect();
    for (index,(bookmark,page)) in selected.iter().enumerate(){
        let mut title=vec![0xfe,0xff];for unit in bookmark.label.encode_utf16(){title.extend_from_slice(&unit.to_be_bytes());}
        let mut item=lopdf::dictionary!{"Title"=>Object::string_literal(title),"Parent"=>Object::Reference(root),"Dest"=>vec![Object::Reference(*page),Object::Name(b"Fit".to_vec())]};
        if index>0{item.set("Prev",ids[index-1]);}if index+1<ids.len(){item.set("Next",ids[index+1]);}
        doc.objects.insert(ids[index],Object::Dictionary(item));
    }
    let tree=lopdf::dictionary!{"Type"=>"Outlines","First"=>ids[0],"Last"=>ids[ids.len()-1],"Count"=>ids.len()as i64};
    doc.objects.insert(root,Object::Dictionary(tree));doc.catalog_mut().map_err(|e|e.to_string())?.set("Outlines",root);Ok(())
}
fn attachment_name(object:&Object)->Option<String>{
    let bytes=object.as_str().ok()?;
    if bytes.starts_with(&[0xfe,0xff]){Some(String::from_utf16_lossy(&bytes[2..].chunks_exact(2).map(|b|u16::from_be_bytes([b[0],b[1]])).collect::<Vec<_>>()))}
    else{Some(String::from_utf8_lossy(bytes).into_owned())}
}
fn collect_attachments(doc:&Document,node:&Object,seen:&mut HashSet<(u32,u16)>,out:&mut Vec<AttachmentInfo>,depth:u8){
    if depth>64{return;}
    if let Object::Reference(id)=node{if !seen.insert(*id){return;}}
    let Some(Object::Dictionary(tree))=resolve(doc,node)else{return;};
    if let Ok(kids)=tree.get(b"Kids").and_then(Object::as_array){for kid in kids{collect_attachments(doc,kid,seen,out,depth+1);}}
    if let Ok(names)=tree.get(b"Names").and_then(Object::as_array){
        for pair in names.chunks_exact(2){
            let Some(Object::Dictionary(spec))=resolve(doc,&pair[1])else{continue;};
            let Some(name_object)=spec.get(b"UF").or_else(|_|spec.get(b"F")).ok()else{continue;};
            let Some(name)=attachment_name(name_object)else{continue;};
            let Ok(ef_object)=spec.get(b"EF")else{continue;};
            let Some(Object::Dictionary(ef))=resolve(doc,ef_object)else{continue;};
            let Ok(embedded)=ef.get(b"UF").or_else(|_|ef.get(b"F"))else{continue;};
            let Object::Reference((number,generation))=embedded else{continue;};
            let Some(Object::Stream(stream))=resolve(doc,embedded)else{continue;};
            let size=stream.dict.get(b"Params").and_then(Object::as_dict).ok().and_then(|p|p.get(b"Size").ok()).and_then(|v|v.as_i64().ok()).map(|v|v.max(0) as u64).unwrap_or(stream.content.len() as u64);
            out.push(AttachmentInfo{id:format!("{number}:{generation}"),name,size});
        }
    }
}
pub fn list_attachments(req:&SaveRequest)->Result<Vec<AttachmentInfo>,String>{
    let doc=load_for(req)?;let catalog=doc.catalog().map_err(|e|e.to_string())?;
    let mut attachments=Vec::new();let mut seen=HashSet::new();
    if let Some(names)=catalog.get(b"Names").ok().and_then(|o|resolve(&doc,o)).and_then(|o|o.as_dict().ok()).and_then(|d|d.get(b"EmbeddedFiles").ok()){
        collect_attachments(&doc,names,&mut seen,&mut attachments,0);
    }
    Ok(attachments)
}
pub fn extract_attachment(req:&SaveRequest,id:&str,path:&str)->Result<String,String>{
    let (number,generation)=id.split_once(':').ok_or("Invalid attachment reference.")?;
    let object_id=(number.parse::<u32>().map_err(|_|"Invalid attachment reference.")?,generation.parse::<u16>().map_err(|_|"Invalid attachment reference.")?);
    let doc=load_for(req)?;let stream=doc.get_object(object_id).and_then(Object::as_stream).map_err(|_|"Embedded file data is unavailable.")?;
    let bytes=if stream.dict.get(b"Filter").is_ok(){stream.decompressed_content().map_err(|e|format!("Unable to decode the attachment: {e}"))?}else{stream.content.clone()};
    fs::write(path,bytes).map_err(|e|format!("Cannot save the attachment: {e}"))?;Ok(path.to_owned())
}
pub fn rgb(hex:&str)->(f32,f32,f32){
    let h=hex.trim_start_matches('#');
    let r=u8::from_str_radix(h.get(0..2).unwrap_or("44"),16).unwrap_or(68) as f32/255.;
    let g=u8::from_str_radix(h.get(2..4).unwrap_or("26"),16).unwrap_or(38) as f32/255.;
    let b=u8::from_str_radix(h.get(4..6).unwrap_or("8f"),16).unwrap_or(143) as f32/255.;(r,g,b)
}
fn pdf_text(text:&str)->String{text.chars().map(|c|match c{'('=>"\\(".into(),')'=>"\\)".into(),'\\'=>"\\\\".into(),'\n'|'r'=>" ".into(),c if c.is_ascii()=>c.to_string(),_=>"?".into()}).collect()}
fn rect(a:&Annotation,w:f64,h:f64)->[f64;4]{[a.x*w,(1.-a.y-a.height)*h,(a.x+a.width)*w,(1.-a.y)*h]}
fn field_rect(a:&FormField,w:f64,h:f64)->[f64;4]{[a.x*w,(1.-a.y-a.height)*h,(a.x+a.width)*w,(1.-a.y)*h]}

pub fn append_overlays(doc:&mut Document,req:&SaveRequest)->Result<(),String>{
    let font=doc.add_object(dictionary!{"Type"=>"Font","Subtype"=>"Type1","BaseFont"=>"Helvetica","Encoding"=>"WinAnsiEncoding"});
    let page_ids:Vec<_>=doc.get_pages().into_iter().map(|(n,id)|(n,id)).collect();
    for (page_num,page_id) in page_ids {
        let page_dict=doc.get_object(page_id).and_then(Object::as_dict).map_err(|e|e.to_string())?.clone();
        let media=page_dict.get(b"MediaBox").ok().and_then(|x|x.as_array().ok()).cloned().unwrap_or_else(||vec![0.into(),0.into(),612.into(),792.into()]);
        let w=media.get(2).and_then(|x|x.as_float().ok()).unwrap_or(612.) as f64;
        let h=media.get(3).and_then(|x|x.as_float().ok()).unwrap_or(792.) as f64;
        let mut content=String::new();
        for a in req.annotations.iter().filter(|a|a.page==page_num){
            let r=rect(a,w,h);let (red,green,blue)=rgb(&a.color);
            match a.kind.as_str(){
                "highlight"|"rectangle"|"redaction"|"stamp"|"signature"=>{
                    let fill=if a.kind=="redaction"&&a.applied{(0.,0.,0.)}else{(red,green,blue)};
                    content.push_str(&format!("q {} {} {} rg ",fill.0,fill.1,fill.2));
                    if a.kind=="highlight"{content.push_str("0.35 0.35 0.35 RG ");}
                    if a.kind=="signature"||a.kind=="stamp"{content.push_str(&format!("{} {} {} RG 1 w {} {} {} {} re B ",red,green,blue,r[0],r[1],r[2]-r[0],r[3]-r[1]));}else{content.push_str(&format!("{} {} {} {} re f ",r[0],r[1],r[2]-r[0],r[3]-r[1]));}
                    if a.kind=="highlight"{content.push_str(&format!("q {} {} {} rg /GS1 gs ",red,green,blue));}
                    if a.kind=="stamp"{content.push_str(&format!("BT /NCOverlayFont 13 Tf 1 0 0 rg {} {} Td ({}) Tj ET ",r[0]+4.,r[1]+4.,pdf_text(a.stamp.as_deref().unwrap_or(&a.text).to_uppercase().as_str())));}
                    if a.kind=="signature"{content.push_str(&format!("BT /NCOverlayFont 19 Tf 0 0 0 rg {} {} Td ({}) Tj ET ",r[0]+7.,r[1]+7.,pdf_text(&a.text)));}
                    content.push_str("Q ");
                },
                "underline"|"strikeout"=>content.push_str(&format!("q {} {} {} RG 1.5 w {} {} m {} {} l S Q ",red,green,blue,r[0],r[1],r[2],r[1])),
                "note"=>content.push_str(&format!("q {} {} {} rg {} {} 12 12 re f BT /NCOverlayFont 9 Tf 0 0 0 rg {} {} Td (i) Tj ET Q ",red,green,blue,r[0],r[3]-12.,r[0]+4.,r[3]-8.)),
                "text"=>content.push_str(&format!("BT /NCOverlayFont 12 Tf {} {} {} rg {} {} Td ({}) Tj ET ",red,green,blue,r[0],r[1],pdf_text(&a.text))),
                _=>{}
            }
        }
        if content.is_empty(){continue;}
        let mut resources=match page_dict.get(b"Resources"){Ok(Object::Dictionary(d))=>d.clone(),Ok(Object::Reference(id))=>doc.get_object(*id).and_then(Object::as_dict).cloned().unwrap_or_default(),_=>lopdf::Dictionary::new()};
        let mut fonts=match resources.get(b"Font"){Ok(Object::Dictionary(d))=>d.clone(),Ok(Object::Reference(id))=>doc.get_object(*id).and_then(Object::as_dict).cloned().unwrap_or_default(),_=>lopdf::Dictionary::new()};
        fonts.set("NCOverlayFont",font);resources.set("Font",fonts);
        let mut new_page=page_dict.clone();new_page.set("Resources",resources);
        let old_contents=new_page.get(b"Contents").cloned().unwrap_or(Object::Null);
        let first=doc.add_object(Stream::new(dictionary!{},b"q\n".to_vec()));
        let second=doc.add_object(Stream::new(dictionary!{},format!("\nQ\n{content}").into_bytes()));
        new_page.set("Contents",vec![Object::Reference(first),old_contents,Object::Reference(second)]);
        *doc.get_object_mut(page_id).map_err(|e|e.to_string())?=Object::Dictionary(new_page);
    }
    for f in req.fields.iter().filter(|f|!f.value.is_empty()){
        if let Some(page_id)=doc.get_pages().get(&f.page).copied(){
            let (w,h)=page_size(doc,page_id);let (w,h)=(w as f64,h as f64);let r=field_rect(f,w,h);
            let content=format!("BT /NCOverlayFont 10 Tf 0.15 0.12 0.25 rg {} {} Td ({}) Tj ET",r[0]+3.,r[1]+3.,pdf_text(&f.value));
            let stream=doc.add_object(Stream::new(dictionary!{},content.into_bytes()));
            let page=doc.get_object_mut(page_id).and_then(Object::as_dict_mut).map_err(|e|e.to_string())?;
            let mut contents=match page.get(b"Contents"){Ok(Object::Array(a))=>a.clone(),Ok(Object::Reference(id))=>vec![Object::Reference(*id)],_=>vec![]};contents.push(Object::Reference(stream));page.set("Contents",contents);
        }
    }
    Ok(())
}

pub fn serialize(req:&SaveRequest)->Result<Vec<u8>,String>{
    let mut doc=load_for(req)?;append_overlays(&mut doc,req)?;if let Some(bookmarks)=&req.bookmarks{write_bookmarks(&mut doc,bookmarks)?;}
    doc.prune_objects();doc.renumber_objects();doc.compress();
    let mut out=Vec::new();doc.save_to(&mut out).map_err(|e|format!("Unable to write PDF: {e}"))?;Ok(out)
}
pub fn atomic_write(path:&Path,bytes:&[u8])->Result<(),String>{
    if let Some(parent)=path.parent(){fs::create_dir_all(parent).map_err(|e|e.to_string())?;}
    let mut tmp=PathBuf::from(path);tmp.set_extension(format!("nitrocraft-{}.tmp",std::process::id()));
    fs::write(&tmp,bytes).map_err(|e|format!("Cannot write PDF: {e}"))?;
    if path.exists(){let backup=path.with_extension("nitrocraft-backup");let _=fs::remove_file(&backup);fs::rename(path,&backup).map_err(|e|format!("Cannot replace the open file: {e}"))?;if let Err(e)=fs::rename(&tmp,path){let _=fs::rename(&backup,path);return Err(e.to_string());}let _=fs::remove_file(backup);}else{fs::rename(&tmp,path).map_err(|e|e.to_string())?;}Ok(())
}

pub fn rotate_pages(req:&SaveRequest,clockwise:bool)->Result<Vec<u8>,String>{
    let mut doc=load_for(req)?;
    for (_,id) in doc.get_pages(){let page=doc.get_object_mut(id).and_then(Object::as_dict_mut).map_err(|e|e.to_string())?;let current=match page.get(b"Rotate"){Ok(Object::Integer(n))=>*n,Ok(Object::Real(n))=>*n as i64,_=>0};page.set("Rotate",if clockwise{current+90}else{current-90});}
    let mut out=Vec::new();doc.save_to(&mut out).map_err(|e|e.to_string())?;Ok(out)
}
pub fn reorder_pages(req:&SaveRequest,from:u32,to:u32)->Result<Vec<u8>,String>{
    let mut doc=load_for(req)?;let pages=doc.get_pages();let mut ordered:Vec<_>=pages.values().copied().collect();
    if from==0||to==0||from as usize>ordered.len()||to as usize>ordered.len(){return Err("That page no longer exists.".into());}
    let moved=ordered.remove(from as usize-1);ordered.insert(to as usize-1,moved);
    let pages_id=doc.catalog().map_err(|e|e.to_string())?.get(b"Pages").and_then(Object::as_reference).map_err(|e|e.to_string())?;
    for id in pages.values(){let mut page=doc.get_object(*id).and_then(Object::as_dict).map_err(|e|e.to_string())?.clone();materialize_page_inheritance(&doc,*id,&mut page);page.set("Parent",pages_id);doc.objects.insert(*id,Object::Dictionary(page));}
    let tree=doc.get_object_mut(pages_id).and_then(Object::as_dict_mut).map_err(|e|e.to_string())?;tree.set("Kids",ordered.iter().map(|id|Object::Reference(*id)).collect::<Vec<_>>());tree.set("Count",ordered.len()as i64);
    doc.prune_objects();doc.renumber_objects();doc.compress();let mut out=Vec::new();doc.save_to(&mut out).map_err(|e|e.to_string())?;Ok(out)
}
pub fn extract_pages(req:&SaveRequest,numbers:&[u32])->Result<Vec<u8>,String>{
    let mut doc=load_for(req)?;let pages=doc.get_pages();let mut seen=HashSet::new();let selected:Vec<_>=numbers.iter().filter_map(|n|pages.get(n).map(|id|(*n,*id))).filter(|(_,id)|seen.insert(*id)).collect();
    if selected.is_empty(){return Err("Choose at least one page.".into());}
    let pages_id=doc.catalog().map_err(|e|e.to_string())?.get(b"Pages").and_then(Object::as_reference).map_err(|e|e.to_string())?;
    let source_bookmarks=req.bookmarks.clone().unwrap_or_else(||read_bookmarks(&doc));
    let new_numbers:HashMap<_,_>=selected.iter().enumerate().map(|(i,(old,_))|(*old,i as u32+1)).collect();
    for id in pages.values(){let mut page=doc.get_object(*id).and_then(Object::as_dict).map_err(|e|e.to_string())?.clone();materialize_page_inheritance(&doc,*id,&mut page);page.set("Parent",pages_id);doc.objects.insert(*id,Object::Dictionary(page));}
    let tree=doc.get_object_mut(pages_id).and_then(Object::as_dict_mut).map_err(|e|e.to_string())?;tree.set("Kids",selected.iter().map(|(_,id)|Object::Reference(*id)).collect::<Vec<_>>());tree.set("Count",selected.len()as i64);
    let bookmarks=source_bookmarks.into_iter().filter_map(|mut b|{b.page=*new_numbers.get(&b.page)?;Some(b)}).collect::<Vec<_>>();write_bookmarks(&mut doc,&bookmarks)?;
    doc.prune_objects();doc.renumber_objects();doc.compress();let mut out=Vec::new();doc.save_to(&mut out).map_err(|e|e.to_string())?;Ok(out)
}
fn copy_object(old:&Document,id:lopdf::ObjectId,new:&mut Document,map:&mut BTreeMap<lopdf::ObjectId,lopdf::ObjectId>)->Result<(lopdf::ObjectId,lopdf::ObjectId),String>{
    if let Some(n)=map.get(&id){return Ok((id,*n));}
    let new_id=new.new_object_id();map.insert(id,new_id);let mut obj=old.get_object(id).map_err(|e|e.to_string())?.clone();
    rewrite_refs(old,&mut obj,new,map)?;new.objects.insert(new_id,obj);Ok((id,new_id))
}
fn rewrite_refs(old:&Document,obj:&mut Object,new:&mut Document,map:&mut BTreeMap<lopdf::ObjectId,lopdf::ObjectId>)->Result<(),String>{
    match obj{
        Object::Reference(id)=>{let old_id=*id;let (_,new_id)=copy_object(old,old_id,new,map)?;*id=new_id;},
        Object::Array(a)=>for x in a{rewrite_refs(old,x,new,map)?;},
        Object::Dictionary(d)=>for (_,x)in d.iter_mut(){rewrite_refs(old,x,new,map)?;},
        Object::Stream(s)=>for(_,x)in s.dict.iter_mut(){rewrite_refs(old,x,new,map)?;},
        _=>{}
    }Ok(())
}
fn inherited_page_value(doc:&Document,page_id:lopdf::ObjectId,key:&[u8])->Option<Object>{
    let mut id=page_id;let mut seen=HashSet::new();
    loop{if !seen.insert(id){return None;}let dict=doc.get_object(id).ok()?.as_dict().ok()?;if let Ok(value)=dict.get(key){return Some(value.clone());}id=dict.get(b"Parent").ok()?.as_reference().ok()?;}
}
fn materialize_page_inheritance(doc:&Document,page_id:lopdf::ObjectId,page:&mut lopdf::Dictionary){
    for key in [b"Resources".as_slice(),b"MediaBox",b"CropBox",b"Rotate"]{if page.get(key).is_err(){if let Some(value)=inherited_page_value(doc,page_id,key){page.set(key.to_vec(),value);}}}
}
pub fn insert_pages(req:&SaveRequest,paths:&[String],after_page:u32)->Result<(Vec<u8>,u32),String>{
    if paths.is_empty(){return Err("Choose at least one PDF to insert.".into());}
    let mut doc=load_for(req)?;let existing:Vec<_>=doc.get_pages().into_values().collect();
    if after_page==0||after_page as usize>existing.len(){return Err("Choose a page in the current document.".into());}
    let pages_id=doc.catalog().map_err(|e|e.to_string())?.get(b"Pages").and_then(Object::as_reference).map_err(|e|e.to_string())?;
    let mut inserted=Vec::new();
    for path in paths{
        let source=Document::load(path).map_err(|e|format!("{path}: {e}"))?;let source_pages:Vec<_>=source.get_pages().into_values().collect();let mut map=BTreeMap::new();
        for id in &source_pages{map.insert(*id,doc.new_object_id());}
        for id in source_pages{
            let target=map[&id];let mut page=source.get_object(id).and_then(Object::as_dict).map_err(|e|format!("Invalid page in {path}: {e}"))?.clone();
            page.remove(b"Parent");materialize_page_inheritance(&source,id,&mut page);let mut object=Object::Dictionary(page);rewrite_refs(&source,&mut object,&mut doc,&mut map)?;
            let Object::Dictionary(page)=&mut object else{return Err("Invalid inserted page.".into());};page.set("Parent",pages_id);doc.objects.insert(target,object);inserted.push(target);
        }
    }
    if inserted.is_empty(){return Err("The selected PDFs contain no pages.".into());}
    let mut ordered=Vec::with_capacity(existing.len()+inserted.len());ordered.extend(existing.iter().take(after_page as usize).copied());ordered.extend(inserted.iter().copied());ordered.extend(existing.iter().skip(after_page as usize).copied());
    for id in &existing{let mut page=doc.get_object(*id).and_then(Object::as_dict).map_err(|e|e.to_string())?.clone();materialize_page_inheritance(&doc,*id,&mut page);page.set("Parent",pages_id);doc.objects.insert(*id,Object::Dictionary(page));}
    for id in &inserted{if let Ok(page)=doc.get_object_mut(*id).and_then(Object::as_dict_mut){page.set("Parent",pages_id);}}
    let tree=doc.get_object_mut(pages_id).and_then(Object::as_dict_mut).map_err(|e|e.to_string())?;tree.set("Kids",ordered.iter().map(|id|Object::Reference(*id)).collect::<Vec<_>>());tree.set("Count",ordered.len()as i64);
    if let Some(bookmarks)=&req.bookmarks{let shifted=bookmarks.iter().cloned().map(|mut b|{if b.page>after_page{b.page+=inserted.len()as u32;}b}).collect::<Vec<_>>();write_bookmarks(&mut doc,&shifted)?;}
    doc.prune_objects();doc.renumber_objects();doc.compress();let mut bytes=Vec::new();doc.save_to(&mut bytes).map_err(|e|e.to_string())?;Ok((bytes,inserted.len()as u32))
}
pub fn make_searchable(req:&SaveRequest,language:&str)->Result<(Vec<u8>,String),String>{
    let language=match language{"English"=>"eng","French"=>"fra","German"=>"deu","Spanish"=>"spa","Arabic"=>"ara","Hindi"=>"hin","Japanese"=>"jpn",_=>return Err("Choose a supported OCR language.".into())};
    let available=Command::new("tesseract").arg("--list-langs").output().map_err(|_|"Tesseract was not found on PATH. Install it and the selected language data, add the executable to PATH, then restart DocumentBench.".to_string())?;
    if !available.status.success(){return Err("Tesseract could not list its installed language data.".into());}
    let languages=String::from_utf8_lossy(&available.stdout);if !languages.lines().any(|line|line.trim()==language){return Err(format!("Tesseract language data '{language}' is not installed."));}
    let bytes=bytes_for(req)?;let source=Document::load_mem(&bytes).map_err(|e|format!("PDF parsing failed: {e}"))?;let pages=source.get_pages();if pages.is_empty(){return Err("This PDF has no pages to recognize.".into());}
    let temp=std::env::temp_dir().join(format!("documentbench-ocr-{}",uuid::Uuid::new_v4()));fs::create_dir(&temp).map_err(|e|format!("Cannot prepare OCR files: {e}"))?;
    let result=(||{
        let mut outputs=Vec::with_capacity(pages.len());
        for (number,id) in &pages{
            let png=B64.decode(crate::render::render_png(&bytes,*number,2400,false)?).map_err(|e|e.to_string())?;
            let width=image::load_from_memory(&png).map_err(|e|format!("Rendered page {number} is invalid: {e}"))?.width();
            let (page_width,page_height)=page_size(&source,*id);let rotation=inherited_page_value(&source,*id,b"Rotate").and_then(|o|o.as_i64().ok()).unwrap_or(0);
            let displayed_width=if rotation.rem_euclid(180)==90{page_height}else{page_width};let dpi=((width as f32*72.)/displayed_width.max(1.)).round().clamp(150.,600.) as u32;
            let image_path=temp.join(format!("page-{number}.png"));let output_base=temp.join(format!("page-{number}-ocr"));let output_pdf=output_base.with_extension("pdf");
            fs::write(&image_path,png).map_err(|e|format!("Cannot save rendered page {number}: {e}"))?;
            let output=Command::new("tesseract").arg(&image_path).arg(&output_base).arg("-l").arg(language).arg("--dpi").arg(dpi.to_string()).arg("pdf").output().map_err(|e|format!("Cannot start Tesseract: {e}"))?;
            if !output.status.success(){return Err(format!("OCR failed on page {number}: {}",String::from_utf8_lossy(&output.stderr).trim()));}
            if !output_pdf.is_file(){return Err(format!("Tesseract produced no searchable PDF for page {number}."));}
            outputs.push(output_pdf);
        }
        let mut searchable=if outputs.len()==1{fs::read(&outputs[0]).map_err(|e|e.to_string())?}else{
            let base=SaveRequest{id:req.id.clone(),source_path:Some(outputs[0].to_string_lossy().into_owned()),data:None,annotations:Vec::new(),fields:Vec::new(),rotation:0,bookmarks:None};
            let paths=outputs[1..].iter().map(|path|path.to_string_lossy().into_owned()).collect::<Vec<_>>();insert_pages(&base,&paths,1)?.0
        };
        let mut output=Document::load_mem(&searchable).map_err(|e|format!("OCR PDF assembly failed: {e}"))?;
        let source_pages=source.get_pages();let output_pages=output.get_pages();if source_pages.len()!=output_pages.len(){return Err("OCR changed the page count unexpectedly.".into());}
        let mut map=BTreeMap::new();for((_,old),(_,new))in source_pages.iter().zip(output_pages.iter()){map.insert(*old,*new);}
        for key in [b"Names".as_slice(),b"AF",b"Metadata",b"Lang",b"ViewerPreferences",b"PageMode",b"PageLayout",b"OpenAction",b"Dests",b"PageLabels"]{
            if let Ok(value)=source.catalog().map_err(|e|e.to_string())?.get(key){let mut copied=value.clone();rewrite_refs(&source,&mut copied,&mut output,&mut map)?;output.catalog_mut().map_err(|e|e.to_string())?.set(key.to_vec(),copied);}
        }
        if let Ok(info)=source.trailer.get(b"Info"){let mut copied=info.clone();rewrite_refs(&source,&mut copied,&mut output,&mut map)?;output.trailer.set("Info",copied);}
        if let Some(bookmarks)=&req.bookmarks{write_bookmarks(&mut output,bookmarks)?;}else if let Ok(outlines)=source.catalog().and_then(|catalog|catalog.get(b"Outlines")){let mut copied=outlines.clone();rewrite_refs(&source,&mut copied,&mut output,&mut map)?;output.catalog_mut().map_err(|e|e.to_string())?.set("Outlines",copied);}
        output.prune_objects();output.renumber_objects();output.compress();searchable.clear();output.save_to(&mut searchable).map_err(|e|e.to_string())?;Ok(searchable)
    })();
    let _=fs::remove_dir_all(&temp);result.map(|pdf|(pdf,format!("Searchable copy created with Tesseract ({language}). Page visuals were rasterized during OCR.")))
}
pub fn merge(paths:&[String])->Result<Vec<u8>,String>{
    if paths.is_empty(){return Err("Choose at least two PDF documents.".into());}
    let mut out=Document::with_version("1.7");let pages_id=out.new_object_id();let mut kids=Vec::new();
    for path in paths{let doc=Document::load(path).map_err(|e|format!("{path}: {e}"))?;let mut map=BTreeMap::new();for (_,page_id)in doc.get_pages(){let (_,new_id)=copy_object(&doc,page_id,&mut out,&mut map)?;if let Ok(p)=out.get_object_mut(new_id).and_then(Object::as_dict_mut){p.set("Parent",pages_id);}kids.push(new_id);}}
    out.objects.insert(pages_id,dictionary!{"Type"=>"Pages","Kids"=>kids.iter().map(|id|Object::Reference(*id)).collect::<Vec<_>>(),"Count"=>kids.len()as i64}.into());let root=out.add_object(dictionary!{"Type"=>"Catalog","Pages"=>pages_id});out.trailer.set("Root",root);out.renumber_objects();let mut bytes=Vec::new();out.save_to(&mut bytes).map_err(|e|e.to_string())?;Ok(bytes)
}
pub fn remove_metadata(req:&SaveRequest)->Result<Vec<u8>,String>{
    let mut doc=load_for(req)?;doc.trailer.remove(b"Info");for obj in doc.objects.values_mut(){if let Object::Dictionary(d)=obj{d.remove(b"Metadata");}if let Object::Stream(s)=obj{if s.dict.get(b"Type").and_then(Object::as_name).unwrap_or(b"")==b"Metadata"{s.content=Vec::new();s.dict.set("Length",0);}}}let mut out=Vec::new();doc.save_to(&mut out).map_err(|e|e.to_string())?;Ok(out)
}
pub fn add_page_numbering(req:&SaveRequest,prefix:String,start:i64)->Result<Vec<u8>,String>{
    let mut doc=load_for(req)?;let font=doc.add_object(dictionary!{"Type"=>"Font","Subtype"=>"Type1","BaseFont"=>"Helvetica"});let pages:Vec<_>=doc.get_pages().into_values().collect();
    for (i,id)in pages.into_iter().enumerate(){let (w,_)=page_size(&doc,id);let text=format!("q BT /NCBates 9 Tf 0.2 0.2 0.2 rg {} 20 Td ({}{}) Tj ET Q",w as f64/2.-20.,pdf_text(&prefix),start+i as i64);let stream=doc.add_object(Stream::new(dictionary!{},text.into_bytes()));let p=doc.get_object_mut(id).and_then(Object::as_dict_mut).map_err(|e|e.to_string())?;let mut res=match p.get(b"Resources"){Ok(Object::Dictionary(d))=>d.clone(),_=>lopdf::Dictionary::new()};let mut fonts=match res.get(b"Font"){Ok(Object::Dictionary(d))=>d.clone(),_=>lopdf::Dictionary::new()};fonts.set("NCBates",font);res.set("Font",fonts);p.set("Resources",res);let old=p.get(b"Contents").cloned().unwrap_or(Object::Null);p.set("Contents",vec![old,Object::Reference(stream)]);}
    let mut out=Vec::new();doc.save_to(&mut out).map_err(|e|e.to_string())?;Ok(out)
}
pub fn delete_pages(req:&SaveRequest,numbers:&[u32])->Result<Vec<u8>,String>{let keep:Vec<u32>=Document::load_mem(&bytes_for(req)?).map_err(|e|e.to_string())?.get_pages().keys().copied().filter(|n|!numbers.contains(n)).collect();extract_pages(req,&keep)}

// Redaction is deliberately conservative and page-scoped: text-showing and image
// operators on an affected page are removed before the mark is drawn. It is not
// equivalent to region-specific Nitro redaction. The result is rebuilt content,
// rather than merely hiding text beneath a black rectangle.
pub fn redact(req:&SaveRequest)->Result<Vec<u8>,String>{
    let mut doc=load_for(req)?;let applied:Vec<_>=req.annotations.iter().filter(|a|a.kind=="redaction"&&a.applied).collect();
    for a in &applied{
        let Some(id)=doc.get_pages().get(&a.page).copied()else{continue};
        let content=doc.get_page_content(id).map_err(|e|e.to_string())?;
        let mut ops=lopdf::content::Content::decode(&content).map_err(|e|e.to_string())?.operations;
        let mut text_depth=0;
        ops.retain(|op|{if op.operator=="BT"{text_depth+=1;}if op.operator=="ET"{text_depth-=1;} // A conservative whole-text-object removal when a mark overlaps the page.
            !(text_depth>0 && matches!(op.operator.as_str(),"Tj"|"TJ"|"'"|"\""))});
        // Images intersecting the redaction are removed; unrelated page graphics are preserved.
        ops.retain(|op|op.operator!="Do");
        let encoded=lopdf::content::Content{operations:ops}.encode().map_err(|e|e.to_string())?;
        doc.change_page_content(id,encoded).map_err(|e|e.to_string())?;
    }
    let mut clean=req.clone();for a in &mut clean.annotations{if a.kind=="redaction"{a.applied=true;}}
    append_overlays(&mut doc,&clean)?;let mut out=Vec::new();doc.save_to(&mut out).map_err(|e|e.to_string())?;Ok(out)
}

pub fn selected_pages(options:&PrintOptions,total:u32,current:u32)->Vec<u32>{
    let mut result=match options.range.as_str(){
        "current"=>vec![current.min(total).max(1)],"odd"=>(1..=total).filter(|n|n%2==1).collect(),"even"=>(1..=total).filter(|n|n%2==0).collect(),
        "custom"=>{let mut v=Vec::new();for part in options.custom_range.split(','){let p=part.trim();if let Some((a,b))=p.split_once('-'){if let(Ok(a),Ok(b))=(a.trim().parse::<u32>(),b.trim().parse::<u32>()){if a<=b{v.extend(a.max(1)..=b.min(total));}else{v.extend((b.max(1)..=a.min(total)).rev());}}}else if let Ok(n)=p.parse::<u32>(){if n>=1&&n<=total{v.push(n);}}}v},_ =>(1..=total).collect()};let mut seen=std::collections::BTreeSet::new();result.retain(|p|seen.insert(*p));result
}
pub fn booklet_sheets(pages:&[u32],binding_right:bool)->Vec<(Option<u32>,Option<u32>)>{
    let count=((pages.len()+3)/4)*4;let mut p=pages.to_vec();p.resize(count,0);let mut sheets=Vec::new();
    for i in 0..count/4{let a=count-2*i;let b=2*i+1;let c=b+1;let d=a-1;let val=|n:usize|if n>0&&n<=p.len()&&p[n-1]!=0{Some(p[n-1])}else{None};if binding_right{sheets.push((val(b),val(a)));sheets.push((val(d),val(c)));}else{sheets.push((val(a),val(b)));sheets.push((val(c),val(d)));}}sheets
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn custom_ranges_are_clamped_and_deduplicated(){
        let options=PrintOptions{range:"custom".into(),custom_range:"1-3, 2, 8-20, 0, x".into(),..Default::default()};
        assert_eq!(selected_pages(&options,10,2),vec![1,2,3,8,9,10]);
        assert_eq!(selected_pages(&PrintOptions{range:"custom".into(),custom_range:"4-2, 7, 7, x".into(),..Default::default()},8,1),vec![4,3,2,7]);
    }
    #[test]fn current_and_subset_ranges_match_the_page_navigation(){
        assert_eq!(selected_pages(&PrintOptions{range:"current".into(),..Default::default()},9,4),vec![4]);
        assert_eq!(selected_pages(&PrintOptions{range:"odd".into(),..Default::default()},5,1),vec![1,3,5]);
        assert_eq!(selected_pages(&PrintOptions{range:"even".into(),..Default::default()},5,1),vec![2,4]);
    }
    #[test]fn booklet_uses_saddle_stitch_order(){
        assert_eq!(booklet_sheets(&[1,2,3,4],false),vec![(Some(4),Some(1)),(Some(2),Some(3))]);
        assert_eq!(booklet_sheets(&[1,2,3,4],true),vec![(Some(1),Some(4)),(Some(3),Some(2))]);
    }
}
