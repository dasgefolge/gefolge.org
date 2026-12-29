use {
    std::{
        cmp::Ordering::{
            self,
            *,
        },
        collections::HashMap,
    },
    enumset::EnumSet,
    futures::stream::TryStreamExt as _,
    itertools::Itertools as _,
    jiff::{
        Span,
        Timestamp,
    },
    lazy_regex::regex_is_match,
    rand::{
        prelude::*,
        rng,
    },
    rocket::{
        FromForm,
        FromFormField,
        State,
        UriDisplayPath,
        form::{
            self,
            Context,
            Contextual,
            Form,
        },
        http::Status,
        request::FromParam,
        response::{
            Redirect,
            content::RawHtml,
        },
        uri,
    },
    rocket_csrf::CsrfToken,
    rocket_util::{
        ContextualExt as _,
        CsrfForm,
        Origin,
        RedirectOrContent,
        ResultExt as _,
        StatusOrError,
        html,
    },
    serde::Serialize,
    serde_json::json,
    serenity::{
        all::Context as DiscordCtx,
        model::prelude::*,
        utils::MessageBuilder,
    },
    serenity_utils::RwFuture,
    sqlx::{
        PgPool,
        Postgres,
        Transaction,
        types::Json,
    },
    gefolge_web_lib::{
        event::{
            AnimalProducts,
            AttendeeId,
            Event,
            Going,
            Id,
            IdParseError,
            LocationInfo,
            OrgaRole,
        },
        lang,
        peter::{
            GEFOLGE,
            lang::MessageBuilderExt as _,
        },
        time::{
            MaybeAwareDateTime,
            MaybeLocalDateTime,
            iter_date_range,
        },
        user::{
            Mensch,
            User,
        },
    },
    crate::{
        IndexError,
        PageKind,
        SqlResultExt as _,
        form::{
            FormUserId,
            form_field,
            full_form,
        },
        page,
        time::{
            format_date_range,
            format_datetime_range,
            format_datetime,
        },
    },
};

pub(crate) struct EventOverview {
    pub(crate) id: Id,
    pub(crate) start: Option<MaybeLocalDateTime>,
    pub(crate) end: Option<MaybeLocalDateTime>,
    pub(crate) event: Event,
}

pub(crate) struct EventsOverview {
    past: Vec<EventOverview>,
    pub(crate) ongoing: Vec<EventOverview>,
    pub(crate) upcoming: Vec<EventOverview>,
}

pub(crate) async fn load_events(transaction: &mut Transaction<'_, Postgres>) -> Result<EventsOverview, IndexError> {
    let now = Timestamp::now();
    let mut past = Vec::default();
    let mut upcoming = Vec::default();
    for row in sqlx::query!(r#"SELECT id AS "id: Id", value AS "value: Json<Event>" FROM json_events"#).fetch_all(&mut **transaction).await.at("load_events")? {
        let start = row.value.0.start(&mut *transaction).await?;
        let end = row.value.0.end(&mut *transaction).await?;
        if end.as_ref().is_none_or(|end| *end > now) { &mut upcoming } else { &mut past }.push(EventOverview { id: row.id, start, end, event: row.value.0 });
    }
    upcoming.sort_unstable_by(|EventOverview { id: id1, start: start1, .. }, EventOverview { id: id2, start: start2, ..}|
        start1.is_none().cmp(&start2.is_none()) // nulls last
            .then_with(|| start1.cmp(start2))
            .then_with(|| id1.cmp(id2))
    );
    let ongoing = upcoming.extract_if(.., |eo| eo.start.as_ref().is_some_and(|start| *start <= now)).collect();
    past.sort_unstable_by(|EventOverview { id: id1, end: end1, .. }, EventOverview { id: id2, end: end2, .. }|
        end2.is_none().cmp(&end1.is_none()) // nulls last
            .then_with(|| end2.cmp(end1))
            .then_with(|| id2.cmp(id1))
    );
    Ok(EventsOverview { past, ongoing, upcoming })
}

#[rocket::get("/event")]
pub(crate) async fn index(db_pool: &State<PgPool>, me: Mensch, uri: Origin<'_>) -> Result<RawHtml<String>, IndexError> {
    let mut transaction = db_pool.begin().await.at("begin (/event)")?;
    let events = load_events(&mut transaction).await?;
    let content = html! {
        @let viewer_data = me.data(&mut transaction).await.at("viewer_data (/event)")?;
        h1 : "Events";
        @if !events.ongoing.is_empty() {
            h2 : "laufende Events";
            ul {
                @for EventOverview { id, start, end, event } in events.ongoing {
                    li {
                        : event.to_html(id);
                        @if let (Some(start), Some(end)) = (start, end) {
                            : " (";
                            : format_datetime_range(&viewer_data, start, end);
                            : ")";
                        }
                    }
                }
            }
        }
        @if !events.upcoming.is_empty() {
            h2 : "zukünftige Events";
            ul {
                @for EventOverview { id, start, end, event } in events.upcoming {
                    li {
                        : event.to_html(id);
                        @if let (Some(start), Some(end)) = (start, end) {
                            : " (";
                            : format_datetime_range(&viewer_data, start, end);
                            : ")";
                        }
                    }
                }
            }
        }
        @if !events.past.is_empty() {
            h2 : "vergangene Events";
            ul {
                @for EventOverview { id, start, end, event } in events.past {
                    li {
                        : event.to_html(id);
                        @if let (Some(start), Some(end)) = (start, end) {
                            : " (";
                            : format_datetime_range(&viewer_data, start, end);
                            : ")";
                        }
                    }
                }
            }
        }
    };
    Ok(page(transaction, me, &uri, PageKind::Sub(vec![
        html! {
            : "events";
        },
    ]), "Events — Das Gefolge", content).await?)
}

/// Eine ID für ein event, das ab 2026 stattfindet und daher über den Verein organisiert wird.
///
/// For now, we only handle these events in Rust and forward to Python for older events.
#[derive(Clone, Copy, UriDisplayPath)]
pub(crate) struct NewId(Id);

#[derive(Debug, thiserror::Error)]
pub(crate) enum NewIdFromParamError {
    #[error(transparent)] Old(#[from] OldIdError),
    #[error(transparent)] Parse(#[from] IdParseError),
}

impl FromParam<'_> for NewId {
    type Error = NewIdFromParamError;

    fn from_param(param: &str) -> Result<Self, Self::Error> {
        let id = param.parse::<Id>()?;
        Ok(id.try_into()?)
    }
}

impl From<NewId> for Id {
    fn from(NewId(id): NewId) -> Self {
        id
    }
}

#[derive(Debug, thiserror::Error)]
#[error("events that started in 2025 or earlier are not yet handled in Rust")]
pub(crate) struct OldIdError;

impl TryFrom<Id> for NewId {
    type Error = OldIdError;

    fn try_from(id: Id) -> Result<Self, Self::Error> {
        if id.year < 2026 { return Err(OldIdError) }
        Ok(Self(id))
    }
}

#[derive(Debug, thiserror::Error, rocket_util::Error)]
pub(crate) enum GetError {
    #[error(transparent)] Event(#[from] gefolge_web_lib::event::Error),
    #[error(transparent)] Page(#[from] crate::PageError),
    #[error(transparent)] Sql(#[from] sqlx::Error),
    #[error(transparent)] ToMaybeLocal(#[from] gefolge_web_lib::time::ToMaybeLocalError),
    #[error(transparent)] Wiki(#[from] crate::wiki::Error),
}

async fn overview_page(db_pool: &PgPool, me: User, uri: Origin<'_>, csrf: Option<&CsrfToken>, new_id: NewId, ctx: &Context<'_>) -> Result<RawHtml<String>, StatusOrError<GetError>> {
    let now = Timestamp::now();
    let id = Id::from(new_id);
    let mut transaction = db_pool.begin().await.soe()?;
    let viewer_data = me.data(&mut transaction).await.soe()?;
    let Some(event) = Event::load(&mut *transaction, id).await.soe()? else { return Err(StatusOrError::Status(Status::NotFound)) };
    if !me.is_mensch() && event.attendee(AttendeeId::Discord(me.id)).is_none() { return Err(StatusOrError::Status(Status::Unauthorized)) }
    let hauptorga = event.hauptorga(&mut transaction).await.soe()?;
    let location_info = event.location_info(&mut transaction).await.soe()?;
    let content = html! { //TODO translate remaining Jinja code to Horrorshow
        p {
            strong : event.name(id);
            @if let Some(start) = event.start(&mut transaction).await.soe()? {
                @if let Some(end) = event.end(&mut transaction).await.soe()? {
                    @if end < now {
                        : " fand vom ";
                    } else {
                        : " findet vom ";
                    }
                    : format_datetime(&viewer_data, start, false);
                    : " bis zum ";
                    : format_datetime(&viewer_data, end, false);
                    @match &location_info {
                        LocationInfo::Unknown => : " statt. Der Ort steht noch nicht fest.";
                        LocationInfo::Online => : " online statt.";
                        LocationInfo::Known(loc) => {
                            : " ";
                            : loc;
                            : " statt.";
                        }
                    }
                } else {
                    @if start < now {
                        : " begann am ";
                    } else {
                        : " beginnt am ";
                    }
                    : format_datetime(&viewer_data, start, false);
                    @match &location_info {
                        LocationInfo::Unknown => : ". Ort und Enddatum stehen noch nicht fest.";
                        LocationInfo::Online => : " und findet online statt. Das Enddatum steht noch nicht fest.";
                        LocationInfo::Known(loc) => {
                            : " und findet ";
                            : loc;
                            : " statt. Das Enddatum steht noch nicht fest.";
                        }
                    }
                }
            } else {
                : " ist geplant aber hat noch keinen Termin.";
            }
        }
        @let orga_unassigned = event.orga_unassigned(id);
        @if matches!(location_info, LocationInfo::Unknown | LocationInfo::Known(_)) && !orga_unassigned.is_empty() {
            p {
                : "Wir suchen noch Orga-Menschen für folgende Aufgaben: ";
                : lang::join_opt(orga_unassigned).expect("checked above");
                : ".";
                @if me.is_mensch() {
                    : " Wenn du etwas davon übernehmen möchtest, melde dich bitte bei ";
                    : hauptorga;
                    : ". ";
                    a(href = uri!(_, crate::wiki::main_article("sil-faq"), "#orga")) : "Weitere Infos";
                }
            }
        }
        p {
            a(href = format!("/event/{id}/programm")) : "Programm";
            @if !matches!(location_info, LocationInfo::Online) {
                : " • ";
                a(href = format!("/event/{id}/mensch")) : "Menschen";
            }
            @if let LocationInfo::Known(_) = location_info {
                : " • ";
                a(href = uri!(rooms(new_id))) : "Zimmer";
            }
        }
        /*
        <p>
            {% if event.location is not none and event.location.is_online %}
                {# Programmpunkte #}
                {% set num_programm = event.programm | selectattr('listed') | length %}
                {% if num_programm > 0 %}
                    Aktuell {% if num_programm == 1 %}ist{% else %}sind{% endif %} <a href="{{(g.view_node / 'programm').url}}">{% if num_programm == 1 %}ein Programmpunkt{% else %}{{num_programm}} Programmpunkte{% endif %}</a> geplant.
                {% else %}
                    Aktuell sind noch keine Programmpunkte geplant.
                {% endif %}
            {% elif event.signups | length > 0 %}
                {# Programmpunkte #}
                {% set num_programm = event.programm | selectattr('listed') | length %}
                {% if num_programm > 0 %}
                    Aktuell {% if num_programm == 1 %}ist{% else %}sind{% endif %} <a href="{{(g.view_node / 'programm').url}}">{% if num_programm == 1 %}ein Programmpunkt{% else %}{{num_programm}} Programmpunkte{% endif %}</a> geplant und
                {% else %}
                    Aktuell {% if event.signups | length == 1 %}ist{% else %}sind{% endif %}
                {% endif %}
                {# Menschen #}
                <a href="{{(g.view_node / 'mensch').url}}">{% if event.signups | length == 1 %}ein Mensch{% else %}{{event.signups | length}} Menschen{% endif %}</a> {% if num_programm > 1 and event.signups | length < 2 %}ist{% elif num_programm == 1 and event.signups | length > 1 %}sind{% endif %} angemeldet.
                {# freie Plätze #}
                {% if 'capacity' in event.data %}
                    {% macro block_overview(block_start, block_end, capacity, free) %}
                        Vom {{block_start | dm(event.timezone)}} bis zum {{block_end | dm(event.timezone)}} gibt es {{capacity}} Betten,
                        {% if free > 0 %}
                            von denen noch {% if free > 1 %}{{free}} frei sind{% else %}eins frei ist{% endif %}.
                        {% else %}
                            die mindestens in einer Nacht alle belegt sind.
                        {% endif %}
                    {% endmacro %}
                    {% set ns = namespace(block_start=event.start.date()) %}
                    {% for block_end in event.nights %}
                        {% if event.capacity(block_end) != event.capacity(ns.block_start) %}
                            {{block_overview(ns.block_start, block_end, event.capacity(ns.block_start), event.free(ns.block_start, block_end))}}
                            {% set ns.block_start = block_end %}
                        {% endif %}
                    {% endfor %}
                    {{block_overview(ns.block_start, event.end.date(), event.capacity(ns.block_start), event.free(ns.block_start, event.end.date()))}}
                {% elif event.location is not none and 'capacity' in event.location.data %}
                    {% set capacity = event.location.data['capacity'].value() %}
                    {% set naive_free = capacity - (event.signups | length) %}
                    {% set free = event.free() %}
                    {% if free != naive_free %}
                        Wegen „vielleicht“s und Menschen, die an verschiedenen Tagen da sind, sind aber erst {{capacity - free}} Plätze belegt.
                    {% endif %}
                    {% if free > 0 %}
                        Das Haus hat {{capacity}} Betten, es {% if free > 1 %}sind{% else %}ist{% endif %} also noch {{free}} Bett{% if free > 1 %}en{% endif %} frei.
                    {% else %}
                        Damit ist das Haus zumindest zeitweise voll. {#TODO check for free nights, adjust message accordingly #}
                    {% endif %}
                {% endif %}
            {% else %}
                Aktuell ist noch niemand angemeldet.
            {% endif %}
        </p>
        */
        @if let Some(source) = sqlx::query_scalar!("SELECT text FROM wiki WHERE title = $1 AND namespace = 'event' ORDER BY timestamp DESC LIMIT 1", id as _).fetch_optional(&mut *transaction).await.soe()? {
            : crate::wiki::render_wiki_page(&mut transaction, &source).await.soe()?;
        } else {
            p : "Eventbeschreibung coming soon™";
        }
        h1(id = "signup") : "Anmeldung";
        @if let Some(attendee) = event.attendee(AttendeeId::Discord(me.id)) {
            @let via = attendee.via(&mut transaction).await.soe()?;
            p {
                @if let Some(via) = &via {
                    : via;
                    : " hat";
                } else {
                    : "Du hast";
                }
                : " dich am ";
                : format_datetime(&viewer_data, attendee.signup.to_maybe_local(event.timezone(&mut transaction).await.soe()?).soe()?, false);
                : " angemeldet.";
            }
            p {
                : "Du kannst ";
                a(href = format!("/event/{id}/mensch/{}", me.id)) : "deine Anmeldungsdaten";
                : " jederzeit ";
                a(href = format!("/event/{id}/mensch/{}/edit", me.id)) : "bearbeiten";
                : ". Einige Teile der Eventanmeldung sind noch in Arbeit (z.B. Bettwäsche-Börse). Wenn etwas Neues fertig ist, wirst du auf Discord angepingt."; //TODO
            }
            @if via.is_none() {
                /*
                {% if event.guests | selectattr("via", "equalto", g.user) | length > 0 %}
                    <h2>Gäste</h2>
                    <ul>
                        {% for guest in event.guests | selectattr("via", "equalto", g.user) %}
                            {% if guest in event.signups %}
                                <li><a href="{{(g.view_node / 'mensch' / guest).url}}">{{guest}}</a>: Anmeldung bestätigt</li>
                            {% else %}
                                <li>{{guest}}: noch nicht angemeldet</li> {#TODO link to event/guest-confirm.html.j2 #}
                            {% endif %}
                        {% endfor %}
                    </ul>
                    {% if event.guest_signup_block_reason is not none %}
                        {{event.guest_signup_block_reason | markdown}}
                    {% elif g.user is admin or (event.end is not none and event.end > g.now) %}
                        <p><a href="{{(g.view_node / 'guest').url}}">Weiteren Gast anmelden</a></p>
                    {% endif %}
                {% elif event.guest_signup_block_reason is not none %}
                    {{event.guest_signup_block_reason | markdown}}
                {% else %}
                    */
                    @if event.end(&mut transaction).await.soe()?.is_none_or(|end| end >= now) {
                        p {
                            a(href = uri!(signup_guest_get(new_id))) : "Gast anmelden";
                        }
                    }
                    /*
                {% endif %}
                */
            }
        } else if let LocationInfo::Online = location_info {
            p {
                : "Es gibt keine Anmeldung für das event insgesamt. Du kannst dich einfach für ";
                a(href = format!("/event/{id}/programm")) : "Programmpunkte";
                : " als interessiert eintragen.";
            }
        } else if event.end(&mut transaction).await.soe()?.is_some_and(|end| end < now) {
            p : "Dieses event ist schon vorbei.";
        } else if me.is_mensch() {
            @if let Some(nights) = event.nights(&mut transaction).await.soe()? {
                @let mut errors = ctx.errors().collect_vec();
                : full_form(uri!(post(new_id)), csrf, html! {
                    //TODO lookup user in dolibarr, only ask for email address if not found
                    : form_field("email", &mut errors, html! {
                        label(for = "email") : "Email-Adresse:";
                        input(type = "email", name = "email", value? = ctx.field_value("email"));
                        label(class = "help") : "(Für die Rechnung.)";
                    });
                    @if let Some(ticket_options) = event.ticket_options() {
                        : form_field("ticket_option", &mut errors, html! {
                            label(for = "ticket_option") : "Ticket:";
                            @for option in ticket_options {
                                input(id = format!("ticket_option-{}", option.id), type = "radio", name = "ticket_option", value = option.id, checked? = ctx.field_value("ticket_option").map(|val| val == option.id).unwrap_or_else(|| event.default_ticket_option().is_some_and(|default| default == option.id)));
                                label(for = format!("ticket_option-{}", option.id)) {
                                    : option.display;
                                    : " (";
                                    : option.cost.to_string();
                                    : "/Nacht)";
                                }
                            }
                        });
                    }
                    h2 : "Zeitraum";
                    @for (night_idx, night) in iter_date_range(nights).enumerate() {
                        @let field_id = format!("nights[{night_idx}]");
                        : form_field(&field_id, &mut errors, html! {
                            label(for = field_id) {
                                : format_date_range(night, night.tomorrow().expect("reached end of time"));
                                : ":";
                            }
                            input(id = format!("{field_id}-yes"), type = "radio", name = field_id, value = "yes", checked? = ctx.field_value(&*field_id).is_some_and(|val| val == "yes"));
                            label(for = format!("{field_id}-yes")) : "Ja";
                            input(id = format!("{field_id}-maybe"), type = "radio", name = field_id, value = "maybe", checked? = ctx.field_value(&*field_id).is_none_or(|val| val == "maybe"));
                            label(for = format!("{field_id}-maybe")) : "Vielleicht";
                            input(id = format!("{field_id}-no"), type = "radio", name = field_id, value = "no", checked? = ctx.field_value(&*field_id).is_some_and(|val| val == "no"));
                            label(for = format!("{field_id}-no")) : "Nein";
                        });
                    }
                    //TODO include remaining fields from gefolge_web.event.forms.ProfileForm:
                    // section_room, section_room_intro, room, section_travel, section_travel_intro
                    h2 : "Essen";
                    p : "Bitte trage hier Informationen zu deiner Ernährung ein. Diese Daten werden nur der Orga angezeigt.";
                    : form_field("animal_products", &mut errors, html! {
                        label(for = "animal_products") : "tierische Produkte:";
                        input(id = "animal_products-yes", type = "radio", name = "animal_products", value = "yes", checked? = ctx.field_value("animal_products").is_none_or(|val| val == "yes"));
                        label(for = "animal_products-yes") : "uneingeschränkt";
                        input(id = "animal_products-vegetarian", type = "radio", name = "animal_products", value = "vegetarian", checked? = ctx.field_value("animal_products").is_some_and(|val| val == "vegetarian"));
                        label(for = "animal_products-vegetarian") : "vegetarisch";
                        input(id = "animal_products-vegan", type = "radio", name = "animal_products", value = "vegan", checked? = ctx.field_value("animal_products").is_some_and(|val| val == "vegan"));
                        label(for = "animal_products-vegan") : "vegan";
                    });
                    : form_field("allergies", &mut errors, html! {
                        label(for = "allergies") : "Allergien, Unverträglichkeiten:";
                        input(type = "text", name = "allergies", value? = ctx.field_value("allergies"));
                    });
                    //TODO include remaining fields from gefolge_web.event.forms.ProfileForm:
                    // section_programm, section_programm_intro
                    h2 : "Anmeldung";
                    @if let LocationInfo::Known(loc) = &location_info {
                        @if let Some(hausordnung) = &loc.hausordnung {
                            //TODO track last-changed event and hide if current version has already been accepted. Also show last-changed date
                            : form_field("hausordnung", &mut errors, html! {
                                input(type = "checkbox", id = "hausordnung", name = "hausordnung", checked? = ctx.field_value("hausordnung").is_some_and(|value| value == "on"));
                                label(for = "hausordnung") {
                                    : "Ich habe die ";
                                    a(href = hausordnung) : "Hausordnung";
                                    : " zur Kenntnis genommen.";
                                }
                            });
                        }
                    }
                }, errors, "Anmelden");
            } else {
                p : "Coming soon™";
            }
        } else {
            : "Als Gast kannst du dich nicht selbst anmelden.";
        }
        /*
        {% if event.location is none %}
            <div class="alert alert-warning">
                <strong>Achtung:</strong> Das Haus für dieses event steht noch nicht fest. Je nachdem, wie viele Plätze es hat, kommst du auf die Warteliste. Wenn jemand absagt, rückt der erste Mensch auf der Warteliste nach.
                {% if event.anzahlung is none or event.anzahlung.value > 0 %}
                    Falls kein Platz für dich frei wird, bekommst du deine Anzahlung natürlich zurück.
                {% endif %}
            </div>
        {% elif 'capacity' in event.location.data and event.free() <= 0 %}
            <div class="alert alert-warning">
                <strong>Achtung:</strong> Das Haus ist zumindest zeitweise schon voll. Du kannst dich trotzdem anmelden und kommst dann auf die Warteliste. Wenn jemand absagt, rückt der erste Mensch auf der Warteliste nach. {#TODO check for free nights, adjust message accordingly #}
                {% if event.anzahlung is none or event.anzahlung.value > 0 %}
                    Falls kein Platz für dich frei wird, bekommst du deine Anzahlung natürlich zurück.
                {% endif %}
            </div>
        {% endif %}
        {% if event.signup_block_reason is not none %}
            {{event.signup_block_reason | markdown}}
        {% endif %}
        */
        @if hauptorga == me || event.attendee(AttendeeId::Discord(me.id)).is_some_and(|attendee| !attendee.orga.is_empty()) {
            h1(id = "orga") : "Orga";
        }
        @if hauptorga == me {
            h2 : "Hauptorga";
            p : "Hier kannst du die Hauptorga abgeben oder die anderen Orga-Aufgaben zuweisen.";
            @let mut errors = ctx.errors().collect_vec();
            : full_form(uri!(orga_post(new_id)), csrf, html! {
                @for role in event.orga_roles(id) {
                    @let field_id = format!("orga[{role:?}]");
                    : form_field(&field_id, &mut errors, html! {
                        label(for = &field_id) : role.to_string();
                        select(name = &field_id) {
                            @let selected_id = ctx.field_value(&*field_id).and_then(|val| if val.is_empty() {
                                Some(None)
                            } else {
                                val.parse::<UserId>().map(Some).ok()
                            }).unwrap_or_else(|| if let OrgaRole::Haupt = role {
                                Some(hauptorga.id)
                            } else {
                                event.attendees().iter()
                                    .find(|attendee| attendee.orga.contains(role))
                                    .map(|attendee| if let AttendeeId::Discord(id) = attendee.id { id } else { panic!("EventGuest als Orga") })
                            });
                            @if role != OrgaRole::Haupt {
                                option(value = "", selected? = selected_id.is_none()) : "(nicht zugewiesen)";
                            }
                            @let mut users = User::all(&mut transaction);
                            @while let Some(user) = users.try_next().await.soe()? {
                                @if role == OrgaRole::Haupt && user.roles.contains(&gefolge_web_lib::user::VORSITZ) || event.attendee(AttendeeId::Discord(user.id)).is_some() {
                                    option(value = user.id.to_string(), selected? = selected_id == Some(user.id)) : user.long_name();
                                }
                            }
                        }
                    });
                }
            }, errors, "Speichern");
        }
        @if let Some(attendee) = event.attendee(AttendeeId::Discord(me.id)) && !attendee.orga.is_empty() {
            /*
            {% if g.user is admin or event.orga('Essen') == g.user %}
                <h2>Essen</h2>
                <p>Trage bitte jeweils als Programmpunktbeschreibung ein, was es an dem Abend gibt.</p>
                <ul>
                    {% for date in event.nights %}
                        {% set date_info = event.essen(date) %}
                        <li>
                            <a href="{{url_for('event_programmpunkt', event=event.event_id, programmpunkt=date_info.url_part)}}">{{date | dm(event.timezone)}}</a>:
                            {% if date_info.description == '' %}
                                noch nicht eingetragen
                            {% else %}
                                {{date_info.description}}
                            {% endif %}
                            (Orga: {% if date_info.orga is none %}noch nicht eingetragen{% else %}{{date_info.orga}}{% endif %})
                            — <a href="{{url_for('event_programmpunkt_edit', event=event.event_id, programmpunkt='abendessen{:%F}'.format(date))}}">bearbeiten</a>
                        </li>
                    {% endfor %}
                </ul>
            {% endif %}
            */
            @if attendee.orga.contains(OrgaRole::Programm) {
                h2 : "Programm";
                h3 : "Programmpunkt erstellen";
                @let mut errors = ctx.errors().collect_vec();
                : full_form(uri!(programm_post(new_id)), csrf, html! {
                    : form_field("url_part", &mut errors, html! {
                        label(for = "url_part") {
                            : "URL: https://gefolge.org/event/";
                            : id.to_string();
                            : "/programm/";
                        }
                        input(type = "text", name = "url_part", value? = ctx.field_value("url_part"));
                    });
                    : form_field("display_name", &mut errors, html! {
                        label(for = "display_name") : "Titel:";
                        input(type = "text", name = "display_name", value? = ctx.field_value("display_name"));
                    });
                    : form_field("subtitle", &mut errors, html! {
                        label(for = "subtitle") : "Untertitel:";
                        input(type = "text", name = "subtitle", value? = ctx.field_value("subtitle"));
                        label(class = "help") : "(Wird auf dem Info-Beamer und im Zeitplan angezeigt.)";
                    });
                    //TODO include remaining fields from gefolge_web.event.forms.ProgrammForm:
                    // orga, start, end, description
                    : form_field("css_class", &mut errors, html! {
                        label(for = "css_class") : "Kategorie:";
                        input(id = "css_class-meta", type = "radio", name = "css_class", value = "meta", checked? = ctx.field_value("css_class").is_some_and(|val| val == "meta"));
                        label(for = "css_class-meta") : "Kernprogramm, meta";
                        input(id = "css_class-essen", type = "radio", name = "css_class", value = "essen", checked? = ctx.field_value("css_class").is_some_and(|val| val == "essen"));
                        label(for = "css_class-essen") : "Essen";
                        input(id = "css_class-trip", type = "radio", name = "css_class", value = "trip", checked? = ctx.field_value("css_class").is_some_and(|val| val == "trip"));
                        label(for = "css_class-trip") : "Ausflug";
                        input(id = "css_class-reqsignup", type = "radio", name = "css_class", value = "reqsignup", checked? = ctx.field_value("css_class").is_some_and(|val| val == "reqsignup"));
                        label(for = "css_class-reqsignup") : "Voranmeldung nötig";
                        input(id = "css_class-other", type = "radio", name = "css_class", value = "other", checked? = ctx.field_value("css_class").is_none_or(|val| val == "other"));
                        label(for = "css_class-other") : "Sonstiges";
                    });
                    : form_field("verein", &mut errors, html! {
                        input(type = "checkbox", id = "verein", name = "verein", checked? = ctx.field_value("verein").map_or(false, |value| value == "on"));
                        label(for = "verein") : "nur für Vereinsmitglieder";
                    });
                }, errors, "Programmpunkt erstellen");
            }
            /*
            {% if g.user is admin or event.orga('Schlüssel') == g.user %}
                <h2>Schlüssel</h2>
                <p>Coming soon™</p> {#TODO#}
            {% endif %}
            */
        }
    };
    Ok(page(transaction, me, &uri, PageKind::Sub(vec![
        html! {
            : "events";
        },
        html! {
            : event.name(id);
        },
    ]), &event.name(id), content).await.soe()?)
}

#[rocket::get("/event/<id>")]
pub(crate) async fn get(db_pool: &State<PgPool>, me: User, uri: Origin<'_>, csrf: Option<CsrfToken>, id: NewId) -> Result<RawHtml<String>, StatusOrError<GetError>> {
    overview_page(db_pool, me, uri, csrf.as_ref(), id, &Context::default()).await
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct SignupForm {
    #[field(default = String::new())]
    csrf: String,
    email: String,
    ticket_option: Option<String>,
    nights: Vec<Going>,
    animal_products: AnimalProducts,
    allergies: String,
    hausordnung: bool,
}

#[derive(Debug, thiserror::Error, rocket_util::Error)]
pub(crate) enum PostError {
    #[error(transparent)] Event(#[from] gefolge_web_lib::event::Error),
    #[error(transparent)] Form(#[from] GetError),
    #[error(transparent)] Serenity(#[from] serenity::Error),
    #[error(transparent)] Sql(#[from] sqlx::Error),
    #[error("failed to allocate event guest ID")]
    EventGuestId,
}

#[rocket::post("/event/<id>", data = "<form>")]
pub(crate) async fn post(discord_ctx: &State<RwFuture<DiscordCtx>>, db_pool: &State<PgPool>, me: Mensch, uri: Origin<'_>, csrf: Option<CsrfToken>, id: NewId, form: Form<Contextual<'_, SignupForm>>) -> Result<RedirectOrContent, StatusOrError<PostError>> {
    let mut transaction = db_pool.begin().await.soe()?;
    let Some(event) = Event::load(&mut *transaction, id.0).await.soe()? else { return Err(StatusOrError::Status(Status::NotFound)) };
    let location_info = event.location_info(&mut transaction).await.soe()?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    Ok(if let Some(ref value) = form.value {
        if event.attendee(AttendeeId::Discord(me.id)).is_some() {
            form.context.push_error(form::Error::validation("Du bist schon angemeldet."));
        }
        //TODO port more validation from Python
        if value.email.is_empty() {
            form.context.push_error(form::Error::validation("Wir benötigen deine Email-Adresse für die Rechnung.").with_name("email"));
        } else if !regex_is_match!(r"^[a-zA-Z0-9.!#$%&'*+\/=?^_`{|}~-]+@[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?(?:\.[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?)*$", &value.email) { //FROM https://html.spec.whatwg.org/multipage/input.html#valid-e-mail-address
            form.context.push_error(form::Error::validation("Das ist keine Email-Adresse.").with_name("email"));
        }
        if let Some(ticket_options) = event.ticket_options() {
            if let Some(ticket_option) = &value.ticket_option {
                if !ticket_options.iter().any(|option| option.id == *ticket_option) {
                    form.context.push_error(form::Error::validation("Unbekanntes Ticket. Bitte melde diesen Fehler im #dev.").with_name("ticket_option"));
                }
            } else {
                form.context.push_error(form::Error::validation("Wähle bitte ein Ticket aus.").with_name("ticket_option"));
            }
        } else {
            if value.ticket_option.is_some() {
                form.context.push_error(form::Error::validation("Dieses Event hat keine Ticketoptionen. Bitte melde diesen Fehler im #dev.").with_name("ticket_option"));
            }
        }
        if let Some(nights) = event.nights(&mut transaction).await.soe()? {
            if i64::try_from(value.nights.len()).ok().is_none_or(|num_nights| nights.start.checked_add(Span::new().days(num_nights)).ok().is_none_or(|end| end != nights.end)) {
                form.context.push_error(form::Error::validation("Falsche Anzahl Übernachtungsinfos im Formular. Bitte melde diesen Fehler im #dev."));
            }
        } else {
            form.context.push_error(form::Error::validation("Die Anmeldungen für dieses Event sind noch nicht offen, weil der Zeitraum noch nicht fest steht."));
        }
        if let LocationInfo::Known(loc) = &location_info {
            if loc.hausordnung.is_some() && !value.hausordnung {
                form.context.push_error(form::Error::validation("Lies bitte die Hausordnung, bevor du dich anmeldest.").with_name("hausordnung"));
            }
        }
        if form.context.errors().next().is_some() {
            RedirectOrContent::Content(overview_page(db_pool, me.into(), uri, csrf.as_ref(), id, &form.context).await.map_err(StatusOrError::err_into)?)
        } else {
            let now = MaybeAwareDateTime::Aware(Timestamp::now());
            let mut menschen = sqlx::query_scalar!(r#"SELECT value -> 'menschen' AS "menschen: Json<Vec<serde_json::Value>>" FROM json_events WHERE id = $1"#, id.0 as _).fetch_one(&mut *transaction).await.soe()?.map(|Json(menschen)| menschen).unwrap_or_default();
            menschen.push(json!({ // using untyped JSON here to avoid deleting any data that's not yet deserialized into the Attendee struct
                "id": me.id,
                "email": value.email,
                "food": {
                    "allergies": value.allergies,
                    "animalProducts": value.animal_products,
                },
                "hausordnung": value.hausordnung,
                "nights": iter_date_range(event.nights(&mut transaction).await.soe()?.expect("validated")).zip_eq(&value.nights).map(|(night, going)| (night.strftime("%F").to_string(), json!({
                    "going": going,
                    "lastUpdated": now,
                    "log": [
                        {
                            "time": now,
                            "going": going,
                        },
                    ],
                }))).collect::<serde_json::Map<_, _>>(),
                "signup": now,
                "ticket": value.ticket_option,
            }));
            sqlx::query!("UPDATE json_events SET value = JSONB_SET(value, '{menschen}', $1) WHERE id = $2", Json(menschen) as _, id.0 as _).execute(&mut *transaction).await.soe()?;
            if let Some(role) = event.discord_role() {
                GEFOLGE.member(&*discord_ctx.read().await, me.id).await.soe()?.add_role(&*discord_ctx.read().await, role).await.soe()?;
            }
            let mut content = MessageBuilder::default();
            content.mention(&me.id);
            content.push(": du bist jetzt für ");
            content.push(event.name(id.0));
            content.push(" angemeldet. Fülle bitte bei Gelegenheit noch dein Profil auf <https://gefolge.org/event/"); //TODO remove this part once signup form is fully ported
            content.push(id.0.to_string());
            content.push("/me/edit> aus. Außerdem kannst du dich auf <https://gefolge.org/event/");
            content.push(id.0.to_string());
            content.push("/programm> für Programmpunkte als interessiert eintragen");
            event.discord_channel().say(&*discord_ctx.read().await, content.build()).await.soe()?;
            transaction.commit().await.soe()?;
            RedirectOrContent::Redirect(Redirect::to(format!("/event/{}/mensch/{}", id.0, me.id)))
        }
    } else {
        RedirectOrContent::Content(overview_page(db_pool, me.into(), uri, csrf.as_ref(), id, &form.context).await.map_err(StatusOrError::err_into)?)
    })
}

async fn signup_guest_form(db_pool: &PgPool, me: Mensch, uri: Origin<'_>, csrf: Option<&CsrfToken>, new_id: NewId, ctx: &Context<'_>) -> Result<RawHtml<String>, StatusOrError<GetError>> {
    let now = Timestamp::now();
    let id = Id::from(new_id);
    let mut transaction = db_pool.begin().await.soe()?;
    let Some(event) = Event::load(&mut *transaction, id).await.soe()? else { return Err(StatusOrError::Status(Status::NotFound)) };
    let location_info = event.location_info(&mut transaction).await.soe()?;
    let content = html! { //TODO translate remaining Jinja code to Horrorshow
        @if let LocationInfo::Online = location_info {
            p : "Für online events können keine Gäste angemeldet werden.";
        } else if event.end(&mut transaction).await.soe()?.is_some_and(|end| end < now) {
            p {
                @let any_guests_invited = event.attendees().iter().any(|attendee| attendee.via_id.is_some_and(|via_id| via_id == me.id));
                : "Hier ";
                @if any_guests_invited {
                    : "konntest";
                } else {
                    : "hättest";
                }
                : " du Gäste für ";
                : event.to_html(id);
                : " anmelden";
                @if any_guests_invited {
                    : " können";
                }
                : ". Das event ist aber schon vorbei.";
            }
        } else {
            p {
                : "Hier kannst du Gäste für ";
                : event.to_html(id);
                : " anmelden. Das können entweder Leute auf unserem Discord-Server mit der Rolle „Gast“ sein, die ihre Anmeldung auch selbst verwalten können, oder andere Leute, deren Anmeldung nur du verwaltest.";
            }
            @if let Some(nights) = event.nights(&mut transaction).await.soe()? {
                /*
                {% if 'capacity' in event.location.data and event.free() <= 0 %}
                    <div class="alert alert-warning">
                        <strong>Achtung:</strong> Das Haus ist zumindest zeitweise schon voll. Du kannst den Gast trotzdem anmelden. Er kommt dann auf die Warteliste. Wenn jemand absagt, rückt der erste Mensch auf der Warteliste nach. {#TODO check for free nights, adjust message accordingly #}
                        {% if event.anzahlung is none or event.anzahlung.value > 0 %}
                            Falls kein Platz frei wird, {% if event.orga('Abrechnung') is treasurer %}bekommst du{% else %}bekommt der Gast{% endif %} die Anzahlung natürlich zurück.
                        {% endif %}
                    </div>
                {% endif %}
                {% if event.guest_signup_block_reason is not none %}
                    {{event.guest_signup_block_reason | markdown}}
                {% else %}
                    */
                    @if event.attendee(AttendeeId::Discord(me.id)).is_some() {
                        p : "Beachte vorher bitte Folgendes:";
                        ul {
                            li {
                                : "Du bist dafür verantwortlich, die Anmeldedaten für den Gast aktuell zu halten und ihn über wichtige Dinge, die im ";
                                a(href = "https://discord.com/channels/355761290809180170/387264349678338049") : "#silvester"; //TODO use channel from event data
                                : " besprochen werden, zu informieren.";
                            }
                            @if let LocationInfo::Known(loc) = &location_info && let Some(hausordnung) = &loc.hausordnung {
                                li {
                                    : "Du bist dafür verantwortlich, dass der Gast die ";
                                    a(href = hausordnung) : "Hausordnung";
                                    : " einhält.";
                                }
                            }
                            @if let Some(ticket_options) = event.ticket_options() {
                                @if let Some(default) = event.default_ticket_option() {
                                    @if let Some(default) = ticket_options.iter().find(|iter_option| iter_option.id == default) {
                                        li {
                                            : "Gäste zahlen immer den normalen Ticketpreis (";
                                            : default.cost.to_string();
                                            : "/Nacht).";
                                        }
                                    }
                                }
                            }
                        }
                        /*
                        {% if event.anzahlung.value > 0 and event.orga('Abrechnung') is treasurer and g.user is not admin and g.user is not treasurer and g.user.balance < event.anzahlung %}
                            <p>Dein aktuelles Guthaben ist {{g.user.balance}}, es fehlen also noch {{event.anzahlung - g.user.balance}} für die Anzahlung. Auf <a href="{{g.user.profile_url}}">deiner Profilseite</a> steht, wie du Guthaben aufladen kannst.</p>
                        {% else %}
                            */
                            @let mut errors = ctx.errors().collect_vec();
                            : full_form(uri!(signup_guest_post(new_id)), csrf, html! {
                                : form_field("person", &mut errors, html! {
                                    label(for = "person") : "Discord-Account:";
                                    select(name = "person") {
                                        option(value = "", selected? = ctx.field_value("person").is_none_or(|val| val.is_empty())) : "(nicht im Gefolge-Discord)";
                                        @let mut users = User::all(&mut transaction);
                                        @while let Some(user) = users.try_next().await.soe()? {
                                            @if user.is_guest() && event.attendee(AttendeeId::Discord(user.id)).is_none() {
                                                option(value = user.id.to_string(), selected? = ctx.field_value("person").is_some_and(|val| val.parse::<UserId>().is_ok_and(|val| val == user.id))) : user.long_name();
                                            }
                                        }
                                    }
                                });
                                : form_field("name", &mut errors, html! {
                                    label(for = "name") : "Name:";
                                    input(type = "text", name = "name", value? = ctx.field_value("name"));
                                    label(class = "help") : "(Nur bei Gästen ohne Discord-Account.)";
                                });
                                : form_field("email", &mut errors, html! {
                                    label(for = "email") : "Email-Adresse:";
                                    input(type = "email", name = "email", value? = ctx.field_value("email"));
                                    label(class = "help") : "(Für die Rechnung.)";
                                });
                                h2 : "Zeitraum";
                                @for (night_idx, night) in iter_date_range(nights).enumerate() {
                                    @let field_id = format!("nights[{night_idx}]");
                                    : form_field(&field_id, &mut errors, html! {
                                        label(for = field_id) {
                                            : format_date_range(night, night.tomorrow().expect("reached end of time"));
                                            : ":";
                                        }
                                        input(id = format!("{field_id}-yes"), type = "radio", name = field_id, value = "yes", checked? = ctx.field_value(&*field_id).is_some_and(|val| val == "yes"));
                                        label(for = format!("{field_id}-yes")) : "Ja";
                                        input(id = format!("{field_id}-maybe"), type = "radio", name = field_id, value = "maybe", checked? = ctx.field_value(&*field_id).is_none_or(|val| val == "maybe"));
                                        label(for = format!("{field_id}-maybe")) : "Vielleicht";
                                        input(id = format!("{field_id}-no"), type = "radio", name = field_id, value = "no", checked? = ctx.field_value(&*field_id).is_some_and(|val| val == "no"));
                                        label(for = format!("{field_id}-no")) : "Nein";
                                    });
                                }
                                //TODO include remaining fields from gefolge_web.event.forms.ProfileForm:
                                // section_room, section_room_intro, room, section_travel, section_travel_intro
                                h2 : "Essen";
                                p : "Bitte trage hier Informationen zur Ernährung des Gastes ein. Diese Daten werden nur der Orga angezeigt.";
                                : form_field("animal_products", &mut errors, html! {
                                    label(for = "animal_products") : "tierische Produkte:";
                                    input(id = "animal_products-yes", type = "radio", name = "animal_products", value = "yes", checked? = ctx.field_value("animal_products").is_none_or(|val| val == "yes"));
                                    label(for = "animal_products-yes") : "uneingeschränkt";
                                    input(id = "animal_products-vegetarian", type = "radio", name = "animal_products", value = "vegetarian", checked? = ctx.field_value("animal_products").is_some_and(|val| val == "vegetarian"));
                                    label(for = "animal_products-vegetarian") : "vegetarisch";
                                    input(id = "animal_products-vegan", type = "radio", name = "animal_products", value = "vegan", checked? = ctx.field_value("animal_products").is_some_and(|val| val == "vegan"));
                                    label(for = "animal_products-vegan") : "vegan";
                                });
                                : form_field("allergies", &mut errors, html! {
                                    label(for = "allergies") : "Allergien, Unverträglichkeiten:";
                                    input(type = "text", name = "allergies", value? = ctx.field_value("allergies"));
                                });
                                //TODO include remaining fields from gefolge_web.event.forms.ProfileForm:
                                // section_programm, section_programm_intro
                            }, errors, "Anmelden");
                            /*
                        {% endif %}
                        */
                    } else {
                        p {
                            : "Bevor du das tun kannst, musst du dich erst ";
                            a(href = uri!(_, get(new_id), "#signup")) : "selbst anmelden";
                            : ".";
                        }
                    }
                    /*
                {% endif %}
                */
            } else {
                p : "Coming soon™";
            }
        }
    };
    Ok(page(transaction, me, &uri, PageKind::Sub(vec![
        html! {
            : "events";
        },
        html! {
            : event.name(id);
        },
        html! {
            : "Gast anmelden";
        },
    ]), &format!("Gast anmelden — {}", event.name(id)), content).await.soe()?)
}

#[rocket::get("/event/<id>/guest")]
pub(crate) async fn signup_guest_get(db_pool: &State<PgPool>, me: Mensch, uri: Origin<'_>, csrf: Option<CsrfToken>, id: NewId) -> Result<RawHtml<String>, StatusOrError<GetError>> {
    signup_guest_form(db_pool, me, uri, csrf.as_ref(), id, &Context::default()).await
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct SignupGuestForm {
    #[field(default = String::new())]
    csrf: String,
    person: Option<FormUserId>,
    #[field(default = String::new())]
    name: String,
    email: String,
    nights: Vec<Going>,
    animal_products: AnimalProducts,
    allergies: String,
}

#[rocket::post("/event/<id>/guest", data = "<form>")]
pub(crate) async fn signup_guest_post(discord_ctx: &State<RwFuture<DiscordCtx>>, db_pool: &State<PgPool>, me: Mensch, uri: Origin<'_>, csrf: Option<CsrfToken>, id: NewId, form: Form<Contextual<'_, SignupGuestForm>>) -> Result<RedirectOrContent, StatusOrError<PostError>> {
    let mut transaction = db_pool.begin().await.soe()?;
    let Some(event) = Event::load(&mut *transaction, id.0).await.soe()? else { return Err(StatusOrError::Status(Status::NotFound)) };
    let mut form = form.into_inner();
    form.verify(&csrf);
    Ok(if let Some(ref value) = form.value {
        if event.attendee(AttendeeId::Discord(me.id)).is_none() {
            form.context.push_error(form::Error::validation("Du musst selbst angemeldet sein, um einen Gast anzumelden."));
        }
        //TODO port more validation from Python
        match (value.person, value.name.trim().is_empty()) {
            (None, false) => if event.attendees().iter().any(|attendee| attendee.name.as_ref().is_some_and(|name| name == value.name.trim())) {
                form.context.push_error(form::Error::validation("Ein Gast mit diesem Namen ist bereits angemeldet.").with_name("name"));
            },
            (None, true) => form.context.push_error(form::Error::validation("Bitte entweder hier einen Namen angeben oder oben einen Discord-Account auswählen.").with_name("name")),
            (Some(_), false) => form.context.push_error(form::Error::validation("Dieses Feld ist dazu da, Leute ohne Discord-Account anzumelden. Für Discord-Gäste sollte es leer gelassen werden. Seinen Anzeigenamen kann ein Discord-Gast selbst ändern, entweder in Discord im Servermenü oder in den Einstellungen auf gefolge.org.").with_name("name")),
            (Some(FormUserId(person)), true) => {
                if let Some(person) = User::from_id(&mut transaction, person).await.soe()? {
                    if !person.is_guest() {
                        form.context.push_error(form::Error::validation(if person.is_mensch() {
                            "Diese:r Discord-Nutzer:in ist kein Gast, sondern ein Gefolgemensch, und sollte sich selbst anmelden."
                        } else {
                            "Diese:r Discord-Nutzer:in wurde noch nicht als Gast freigeschaltet. Bitte ihn:sie, sich einmal kurz im #general vorzustellen und warte, bis ein admin ihn:sie bestätigt."
                        }).with_name("person"));
                    }
                    if event.attendee(AttendeeId::Discord(person.id)).is_some() {
                        form.context.push_error(form::Error::validation("Dieser Gast ist bereits für dieses Event angemeldet.").with_name("person"));
                    }
                } else {
                    form.context.push_error(form::Error::validation("Scheinbar hat diese:r Discord-Nutzer:in den Gefolge-Server mittlerweile verlassen.").with_name("person"));
                }
            }
        }
        if value.email.is_empty() {
            form.context.push_error(form::Error::validation("Wir benötigen die Email-Adresse des Gastes für die Rechnung.").with_name("email"));
        } else if !regex_is_match!(r"^[a-zA-Z0-9.!#$%&'*+\/=?^_`{|}~-]+@[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?(?:\.[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?)*$", &value.email) { //FROM https://html.spec.whatwg.org/multipage/input.html#valid-e-mail-address
            form.context.push_error(form::Error::validation("Das ist keine Email-Adresse.").with_name("email"));
        }
        if let Some(nights) = event.nights(&mut transaction).await.soe()? {
            if i64::try_from(value.nights.len()).ok().is_none_or(|num_nights| nights.start.checked_add(Span::new().days(num_nights)).ok().is_none_or(|end| end != nights.end)) {
                form.context.push_error(form::Error::validation("Falsche Anzahl Übernachtungsinfos im Formular. Bitte melde diesen Fehler im #dev."));
            }
        } else {
            form.context.push_error(form::Error::validation("Die Anmeldungen für dieses Event sind noch nicht offen, weil der Zeitraum noch nicht fest steht."));
        }
        if form.context.errors().next().is_some() {
            RedirectOrContent::Content(signup_guest_form(db_pool, me, uri, csrf.as_ref(), id, &form.context).await.map_err(StatusOrError::err_into)?)
        } else {
            let guest_id = if let Some(FormUserId(person)) = value.person {
                AttendeeId::Discord(person)
            } else {
                AttendeeId::EventGuest((1..100).filter(|id| event.attendee(AttendeeId::EventGuest(*id)).is_none()).choose(&mut rng()).ok_or(PostError::EventGuestId).soe()?)
            };
            let now = MaybeAwareDateTime::Aware(Timestamp::now());
            let mut menschen = sqlx::query_scalar!(r#"SELECT value -> 'menschen' AS "menschen: Json<Vec<serde_json::Value>>" FROM json_events WHERE id = $1"#, id.0 as _).fetch_one(&mut *transaction).await.soe()?.map(|Json(menschen)| menschen).unwrap_or_default();
            menschen.push(json!({ // using untyped JSON here to avoid deleting any data that's not yet deserialized into the Attendee struct
                "id": guest_id,
                "name": value.name.trim(),
                "via": me.id,
                "email": value.email,
                "food": {
                    "allergies": value.allergies,
                    "animalProducts": value.animal_products,
                },
                "hausordnung": true,
                "nights": iter_date_range(event.nights(&mut transaction).await.soe()?.expect("validated")).zip_eq(&value.nights).map(|(night, going)| (night.strftime("%F").to_string(), json!({
                    "going": going,
                    "lastUpdated": now,
                    "log": [
                        {
                            "time": now,
                            "going": going,
                        },
                    ],
                }))).collect::<serde_json::Map<_, _>>(),
                "signup": now,
                "ticket": event.default_ticket_option(),
            }));
            sqlx::query!("UPDATE json_events SET value = JSONB_SET(value, '{menschen}', $1) WHERE id = $2", Json(menschen) as _, id.0 as _).execute(&mut *transaction).await.soe()?;
            if let AttendeeId::Discord(guest_id) = guest_id && let Some(role) = event.discord_role() {
                GEFOLGE.member(&*discord_ctx.read().await, guest_id).await.soe()?.add_role(&*discord_ctx.read().await, role).await.soe()?;
            }
            let mut content = MessageBuilder::default();
            content.mention(&me.id);
            content.push(" hat ");
            match guest_id {
                AttendeeId::Discord(guest_id) => { content.mention(&guest_id); }
                AttendeeId::EventGuest(_) => { content.push_safe(value.name.trim()); }
            }
            content.push(" für ");
            content.push(event.name(id.0));
            content.push(" angemeldet.");
            event.discord_channel().say(&*discord_ctx.read().await, content.build()).await.soe()?;
            transaction.commit().await.soe()?;
            RedirectOrContent::Redirect(Redirect::to(format!("/event/{}/mensch/{}", id.0, guest_id)))
        }
    } else {
        RedirectOrContent::Content(signup_guest_form(db_pool, me, uri, csrf.as_ref(), id, &form.context).await.map_err(StatusOrError::err_into)?)
    })
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct OrgaForm {
    #[field(default = String::new())]
    csrf: String,
    orga: HashMap<OrgaRole, Option<FormUserId>>,
}

#[rocket::post("/event/<id>/orga", data = "<form>")]
pub(crate) async fn orga_post(db_pool: &State<PgPool>, me: Mensch, uri: Origin<'_>, csrf: Option<CsrfToken>, id: NewId, form: Form<Contextual<'_, OrgaForm>>) -> Result<RedirectOrContent, StatusOrError<PostError>> {
    let mut transaction = db_pool.begin().await.soe()?;
    let Some(event) = Event::load(&mut *transaction, id.0).await.soe()? else { return Err(StatusOrError::Status(Status::NotFound)) };
    let mut form = form.into_inner();
    form.verify(&csrf);
    Ok(if let Some(ref value) = form.value {
        if event.hauptorga(&mut transaction).await.soe()? != *me {
            form.context.push_error(form::Error::validation("Dieses Formular kann nur von der Hauptorga verwendet werden."));
        }
        if !(event.orga_roles(id.0) - value.orga.keys().collect::<EnumSet<_>>()).is_empty() {
            form.context.push_error(form::Error::validation("Fehlende Orga-Aufgaben. Bitte melde diesen Fehler im #dev."));
        }
        if form.context.errors().next().is_some() {
            RedirectOrContent::Content(overview_page(db_pool, me.into(), uri, csrf.as_ref(), id, &form.context).await.map_err(StatusOrError::err_into)?)
        } else {
            for (idx, attendee) in event.attendees().iter().enumerate() {
                let roles = value.orga.iter().filter(|(_, orga)| orga.is_some_and(|FormUserId(orga)| if let AttendeeId::Discord(attendee) = attendee.id { orga == attendee } else { false })).map(|(role, _)| role).collect_vec();
                sqlx::query!("UPDATE json_events SET value = JSONB_SET(value, ARRAY['menschen', $1, 'orga'], $2) WHERE id = $3", idx.to_string(), Json(roles) as _, id.0 as _).execute(&mut *transaction).await.soe()?;
            }
            transaction.commit().await.soe()?;
            RedirectOrContent::Redirect(Redirect::to(format!("/event/{}/mensch", id.0)))
        }
    } else {
        RedirectOrContent::Content(overview_page(db_pool, me.into(), uri, csrf.as_ref(), id, &form.context).await.map_err(StatusOrError::err_into)?)
    })
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct ProgrammForm {
    #[field(default = String::new())]
    csrf: String,
    url_part: String,
    display_name: String,
    #[field(default = String::new(), validate = len(..=40))]
    subtitle: String,
    css_class: ProgrammCssClass,
    verein: bool,
}

#[derive(Serialize, FromFormField)]
enum ProgrammCssClass {
    #[serde(rename = "programm-meta")]
    Meta,
    #[serde(rename = "programm-essen")]
    Essen,
    #[serde(rename = "programm-trip")]
    Trip,
    #[serde(rename = "programm-reqsignup")]
    Reqsignup,
    #[serde(rename = "programm-other")]
    Other,
}

#[rocket::post("/event/<id>/programm", data = "<form>")]
pub(crate) async fn programm_post(discord_ctx: &State<RwFuture<DiscordCtx>>, db_pool: &State<PgPool>, me: Mensch, uri: Origin<'_>, csrf: Option<CsrfToken>, id: NewId, form: Form<Contextual<'_, ProgrammForm>>) -> Result<RedirectOrContent, StatusOrError<PostError>> {
    let mut transaction = db_pool.begin().await.soe()?;
    let Some(event) = Event::load(&mut *transaction, id.0).await.soe()? else { return Err(StatusOrError::Status(Status::NotFound)) };
    let mut form = form.into_inner();
    form.verify(&csrf);
    Ok(if let Some(ref value) = form.value {
        if event.attendee(AttendeeId::Discord(me.id)).is_none_or(|attendee| !attendee.orga.contains(OrgaRole::Programm)) {
            form.context.push_error(form::Error::validation("Dieses Formular kann nur von der Programmorga verwendet werden."));
        }
        if event.programmpunkt(&value.url_part).is_some() {
            form.context.push_error(form::Error::validation("Es gibt bereits einen Programmpunkt mit dieser URL.").with_name("url_part"));
        }
        if form.context.errors().next().is_some() {
            RedirectOrContent::Content(overview_page(db_pool, me.into(), uri, csrf.as_ref(), id, &form.context).await.map_err(StatusOrError::err_into)?)
        } else {
            if sqlx::query_scalar!(r#"SELECT value -> 'programm' IS NULL AS "programm_is_null!" FROM json_events WHERE id = $1"#, id.0 as _).fetch_one(&mut *transaction).await.soe()? {
                sqlx::query!("UPDATE json_events SET value = JSONB_INSERT(value, '{programm}', '{}') WHERE id = $1", id.0 as _).execute(&mut *transaction).await.soe()?;
            }
            sqlx::query!("UPDATE json_events SET value = JSONB_SET(value, ARRAY['programm', $1], $2) WHERE id = $3", value.url_part, json!({
                "cssClass": value.css_class,
                "ibSubtitle": value.subtitle,
                "name": value.display_name,
                "requiredRole": value.verein.then_some(gefolge_web_lib::user::VEREIN),
            }), id.0 as _).execute(&mut *transaction).await.soe()?;
            let mut content = MessageBuilder::default();
            content.push("Neuer Programmpunkt auf ");
            if let Some(role) = event.discord_role() {
                content.mention(&role);
            } else {
                content.push_safe(event.name(id.0));
            }
            content.push(": ");
            content.push_named_link_safe_no_preview(&value.display_name, format!("https://gefolge.org/event/{}/programm/{}", id.0, value.url_part));
            content.push(" (Orga gesucht)"); //TODO allow assigning Orga
            event.discord_channel().say(&*discord_ctx.read().await, content.build()).await.soe()?;
            transaction.commit().await.soe()?;
            RedirectOrContent::Redirect(Redirect::to(format!("/event/{}/programm/{}", id.0, value.url_part)))
        }
    } else {
        RedirectOrContent::Content(overview_page(db_pool, me.into(), uri, csrf.as_ref(), id, &form.context).await.map_err(StatusOrError::err_into)?)
    })
}

#[rocket::get("/event/<id>/zimmer")]
pub(crate) async fn rooms(db_pool: &State<PgPool>, me: Mensch, uri: Origin<'_>, id: NewId) -> Result<RawHtml<String>, StatusOrError<GetError>> {
    let id = Id::from(id);
    let mut transaction = db_pool.begin().await.soe()?;
    let Some(event) = Event::load(&mut *transaction, id).await.soe()? else { return Err(StatusOrError::Status(Status::NotFound)) };
    if !me.is_mensch() && event.attendee(AttendeeId::Discord(me.id)).is_none() { return Err(StatusOrError::Status(Status::Unauthorized)) }

    let location_info = event.location_info(&mut transaction).await.soe()?;
    let location_info = match location_info {
        LocationInfo::Unknown | LocationInfo::Online => return Err(StatusOrError::Status(Status::NotFound)),
        LocationInfo::Known(info) => info,
    };

    fn sort_numerically(left: &str, right: &str) -> Ordering {
        match (left.parse::<i32>(), right.parse::<i32>()) {
            (Err(_), Err(_)) => left.cmp(right),
            (Err(_), Ok(_)) => Greater,
            (Ok(_), Err(_)) => Less,
            (Ok(left), Ok(right)) => left.cmp(&right),
        }
    }

    let content = html! {
        h1 {
            : "Zimmerverteilung auf ";
            : event.to_html(id);
        }
        @for (section_name, section) in location_info.rooms.into_iter().sorted_by(|(k1, _), (k2, _)| sort_numerically(k1, k2)) {
            h2 : section_name;
            @for (room_name, room) in section.into_iter().sorted_by(|(k1, _), (k2, _)| sort_numerically(k1, k2)) {
                @let room_attendees = event.attendees()
                    .iter()
                    .filter(|attendee| attendee.room.as_ref().is_some_and(|room| *room == room_name))
                    .collect_vec();
                h3 {
                    : "Zimmer ";
                    : room_name;
                    : " (";
                    : usize::from(room.beds) - room_attendees.len();
                    : " von ";
                    : room.beds;
                    : " Betten frei)";
                }
                ul {
                    @for attendee in room_attendees {
                        li : attendee.to_html(&mut transaction).await.soe()?;
                    }
                }
            }
        }
    };

    Ok(page(transaction, me, &uri, PageKind::Sub(vec![
        html! {
            : "events";
        },
        html! {
            : event.name(id);
        },
        html! {
            : "Zimmer";
        },
    ]), &format!("Zimmer — {}", event.name(id)), content).await.soe()?)
}
